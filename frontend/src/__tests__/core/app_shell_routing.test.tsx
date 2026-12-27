import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from '../../App';
import {
  TOKEN_STORAGE_KEY,
  apiFetch,
  getStoredToken,
  saveMatchingAuthSnapshot,
  saveSnapshot,
  setStoredToken,
} from '../../api/client';
import { modalStack } from '../../components/ModalDialog';
import { AppShell } from '../../layouts/AppShell';
import {
  apiErrorResponse,
  createAdminUser,
  createChannelMonitorResponse,
  createMemberUser,
  createOnboardingMemberUser,
  createTeamMembership,
  createTlUser,
  installFetchMock,
  renderWithProviders,
} from '../../test/testUtils';
import type { UserProfile } from '../../types';
import { pageLoaders } from '../../utils/prefetch';

// Fault-injection state for PageErrorBoundary testing
const faultState = {
  statusThrow: null as Error | null,
};

// Lightweight page stubs injected into pageLoaders so App.tsx's lazy(() => pageLoaders.*())
// executes faithfully without transforming heavy page modules or causing dynamic-import races.
const StubStatusPage = () => {
  if (faultState.statusThrow) {
    throw faultState.statusThrow;
  }
  return <div data-testid="page-status">StatusPage</div>;
};

const StubLoginPage = ({
  onSuccess,
  onGoRegister,
}: {
  onSuccess: (p: UserProfile) => void;
  onGoRegister: () => void;
}) => (
  <div data-testid="page-login">
    <button type="button" onClick={onGoRegister}>
      go-register
    </button>
    <button type="button" onClick={() => onSuccess(createMemberUser())}>
      login-as-member
    </button>
    <button type="button" onClick={() => onSuccess(createOnboardingMemberUser())}>
      login-as-onboarding
    </button>
    <button type="button" onClick={() => onSuccess(createTlUser())}>
      login-as-tl
    </button>
    <button type="button" onClick={() => onSuccess(createAdminUser())}>
      login-as-admin
    </button>
  </div>
);

const StubRegisterPage = ({ onGoLogin }: { onSuccess: (p: UserProfile) => void; onGoLogin: () => void }) => (
  <div data-testid="page-register">
    <button type="button" onClick={onGoLogin}>
      go-login
    </button>
  </div>
);

const StubOnboardingTeamPage = ({
  user,
  onJoined,
  onCheckApproval,
}: {
  user: UserProfile;
  onJoined: (updatedProfile?: UserProfile, reqToken?: string | null) => Promise<void> | void;
  onCheckApproval?: () => Promise<void> | void;
}) => (
  <div data-testid="page-onboarding" data-user-id={user.id}>
    <button
      type="button"
      onClick={() =>
        void onJoined(
          {
            ...user,
            status: 'active',
            team: createTeamMembership({ join_status: 'active' }),
          },
          getStoredToken(),
        )
      }
    >
      join-with-profile
    </button>
    <button
      type="button"
      onClick={() =>
        void onJoined(
          {
            ...user,
            status: 'active',
            team: createTeamMembership({ join_status: 'active' }),
          },
          'stale-different-token',
        )
      }
    >
      join-with-stale-token
    </button>
    <button
      type="button"
      onClick={() =>
        void onJoined(
          {
            ...user,
            status: 'pending_team',
            team: createTeamMembership({ join_status: 'pending' }),
          },
          getStoredToken(),
        )
      }
    >
      join-pending-profile
    </button>
    <button type="button" onClick={() => void onJoined()}>
      join-via-refetch
    </button>
    <button type="button" onClick={() => void onCheckApproval?.()}>
      check-approval
    </button>
  </div>
);

const StubMemberDashboardPage = ({
  onOpenCodexGuide,
  onGoKeys,
  onGoOnboarding,
}: {
  onOpenCodexGuide: () => void;
  onGoKeys: () => void;
  onGoOnboarding: () => void;
}) => (
  <div data-testid="page-me-dashboard">
    <button type="button" onClick={onOpenCodexGuide}>
      dash-codex
    </button>
    <button type="button" onClick={onGoKeys}>
      dash-keys
    </button>
    <button type="button" onClick={onGoOnboarding}>
      dash-onboarding
    </button>
  </div>
);

const StubMemberKeysPage = ({
  onOpenCodexGuide,
}: {
  user: UserProfile;
  onOpenCodexGuide: (keyHint?: string) => void;
}) => (
  <div data-testid="page-me-keys">
    <button type="button" onClick={() => onOpenCodexGuide('sk-live-secret-key')}>
      keys-codex
    </button>
  </div>
);

const StubMemberUsageErrorsPage = () => <div data-testid="page-me-usage">UsagePage</div>;

const StubProfilePage = ({ onGoOnboarding }: { user: UserProfile; onGoOnboarding: () => void }) => (
  <div data-testid="page-me-profile">
    <button type="button" onClick={onGoOnboarding}>
      profile-onboarding
    </button>
  </div>
);

const StubTeamPortalPage = ({ teamId, tab }: { teamId: number; tab: string }) => (
  <div data-testid={`page-team-${tab}`} data-team-id={teamId}>
    Team:{tab}
  </div>
);

const StubAdminOverviewPage = ({ onNavigate }: { onNavigate: (r: string) => void }) => (
  <div data-testid="page-admin-overview">
    <button type="button" onClick={() => onNavigate('admin-accounts')}>
      admin-ov-accounts
    </button>
    <button type="button" onClick={() => onNavigate('unknown-admin-fallback')}>
      admin-ov-unknown
    </button>
  </div>
);

const StubAdminTeamsUsersPage = ({ mode }: { mode: string }) => (
  <div data-testid={`page-admin-${mode}`}>AdminTeamsUsers:{mode}</div>
);

const StubAdminKeysGroupsProxiesPage = ({ mode }: { mode: string }) => (
  <div data-testid={`page-admin-${mode}`}>AdminKGP:{mode}</div>
);

const StubAdminAccountsPage = ({ onGoSettings }: { onGoSettings: () => void }) => (
  <div data-testid="page-admin-accounts">
    <button type="button" onClick={onGoSettings}>
      accounts-settings
    </button>
  </div>
);

const StubAdminSettingsLogsPage = ({ mode }: { mode: string }) => (
  <div data-testid={`page-admin-${mode}`}>AdminSL:{mode}</div>
);

function stubPageLoaders() {
  vi.spyOn(pageLoaders, 'status').mockImplementation(
    () => Promise.resolve({ StatusPage: StubStatusPage }) as never,
  );
  vi.spyOn(pageLoaders, 'login').mockImplementation(
    () => Promise.resolve({ LoginPage: StubLoginPage }) as never,
  );
  vi.spyOn(pageLoaders, 'register').mockImplementation(
    () => Promise.resolve({ RegisterPage: StubRegisterPage }) as never,
  );
  vi.spyOn(pageLoaders, 'onboarding').mockImplementation(
    () => Promise.resolve({ OnboardingTeamPage: StubOnboardingTeamPage }) as never,
  );
  vi.spyOn(pageLoaders, 'memberDashboard').mockImplementation(
    () => Promise.resolve({ MemberDashboardPage: StubMemberDashboardPage }) as never,
  );
  vi.spyOn(pageLoaders, 'memberKeys').mockImplementation(
    () => Promise.resolve({ MemberKeysPage: StubMemberKeysPage }) as never,
  );
  vi.spyOn(pageLoaders, 'memberUsage').mockImplementation(
    () => Promise.resolve({ MemberUsageErrorsPage: StubMemberUsageErrorsPage }) as never,
  );
  vi.spyOn(pageLoaders, 'profile').mockImplementation(
    () => Promise.resolve({ ProfilePage: StubProfilePage }) as never,
  );
  vi.spyOn(pageLoaders, 'teamPortal').mockImplementation(
    () => Promise.resolve({ TeamPortalPage: StubTeamPortalPage }) as never,
  );
  vi.spyOn(pageLoaders, 'adminOverview').mockImplementation(
    () => Promise.resolve({ AdminOverviewPage: StubAdminOverviewPage }) as never,
  );
  vi.spyOn(pageLoaders, 'adminTeamsUsers').mockImplementation(
    () => Promise.resolve({ AdminTeamsUsersPage: StubAdminTeamsUsersPage }) as never,
  );
  vi.spyOn(pageLoaders, 'adminKeysGroupsProxies').mockImplementation(
    () => Promise.resolve({ AdminKeysGroupsProxiesPage: StubAdminKeysGroupsProxiesPage }) as never,
  );
  vi.spyOn(pageLoaders, 'adminAccounts').mockImplementation(
    () => Promise.resolve({ AdminAccountsPage: StubAdminAccountsPage }) as never,
  );
  vi.spyOn(pageLoaders, 'adminSettingsLogs').mockImplementation(
    () => Promise.resolve({ AdminSettingsLogsPage: StubAdminSettingsLogsPage }) as never,
  );
}

// Track mounted App instances so we always flush App's module-level QueryClient before unmount
const activeAppCleanups: Array<() => void> = [];

function mountApp() {
  const result = render(<App />);
  const cleanAndUnmount = () => {
    // First clear token so auth-me becomes disabled on unmount, then trigger storage invalidate
    // so App's module-level QueryClient marks ['auth-me'] stale (null) for the next test.
    localStorage.setItem(TOKEN_STORAGE_KEY, '__reset_stale__');
    act(() => {
      window.dispatchEvent(
        new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: '__reset_stale__' }),
      );
    });
    localStorage.removeItem(TOKEN_STORAGE_KEY);
    result.unmount();
  };
  activeAppCleanups.push(cleanAndUnmount);
  return {
    ...result,
    cleanUnmount: () => {
      const idx = activeAppCleanups.indexOf(cleanAndUnmount);
      if (idx !== -1) activeAppCleanups.splice(idx, 1);
      cleanAndUnmount();
    },
  };
}

function installStandardBackendMock(authProfile: UserProfile | null = null) {
  let currentProfile = authProfile;
  const mock = installFetchMock([
    {
      method: 'GET',
      path: '/api/v1/public/channel-monitor',
      handler: () => createChannelMonitorResponse(),
    },
    {
      method: 'GET',
      path: '/api/v1/auth/me',
      handler: () =>
        currentProfile ? currentProfile : apiErrorResponse(401, 'INVALID_TOKEN', 'unauthorized'),
    },
    { method: 'POST', path: '/api/v1/auth/logout', handler: () => ({ ok: true }) },
    { method: 'GET', path: '/api/v1/me/dashboard', handler: () => ({}) },
    { method: 'GET', path: '/api/v1/me/keys', handler: () => ({ keys: [] }) },
    { method: 'GET', path: '/api/v1/me/groups', handler: () => ({ groups: [] }) },
    { method: 'GET', path: '/api/v1/me/usage', handler: () => ({ items: [] }) },
    { method: 'GET', path: /^\/api\/v1\/team\/\d+\//, handler: () => ({}) },
    { method: 'GET', path: /^\/api\/v1\/admin\//, handler: () => ({}) },
  ]);
  return {
    ...mock,
    setProfile: (p: UserProfile | null) => {
      currentProfile = p;
    },
  };
}

beforeEach(() => {
  faultState.statusThrow = null;
  stubPageLoaders();
});

afterEach(() => {
  while (activeAppCleanups.length > 0) {
    activeAppCleanups.pop()?.();
  }
  faultState.statusThrow = null;
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('layouts/AppShell: role menus, i18n, theme, mobile drawer, prefetch & password alert', () => {
  it('renders role-scoped navigation menus for anonymous, member, pending TL, active TL & admin in zh-CN and en-US', () => {
    const onNavigate = vi.fn();
    const onLogout = vi.fn();
    const onToggleDark = vi.fn();

    // 1. Anonymous user
    const rAnon = renderWithProviders(
      <AppShell
        user={null}
        route="status"
        onNavigate={onNavigate}
        onLogout={onLogout}
        dark={false}
        onToggleDark={onToggleDark}
      >
        <div>body</div>
      </AppShell>,
    );
    expect(screen.getByText('公共视图')).toBeInTheDocument();
    expect(screen.queryByText('工作台')).not.toBeInTheDocument();
    expect(screen.queryByText('管理员控制台')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '登录' }));
    expect(onNavigate).toHaveBeenCalledWith('login');
    fireEvent.click(screen.getByRole('button', { name: '邮箱注册' }));
    expect(onNavigate).toHaveBeenCalledWith('register');
    rAnon.unmount();

    // 2. Active member with must_change_password banner
    const memberWithPwd = createMemberUser({ must_change_password: true });
    const rMem = renderWithProviders(
      <AppShell
        user={memberWithPwd}
        route="me-dashboard"
        onNavigate={onNavigate}
        onLogout={onLogout}
        dark={false}
        onToggleDark={onToggleDark}
      >
        <div>dash</div>
      </AppShell>,
    );
    expect(screen.getByRole('alert')).toHaveTextContent('系统初始化默认密码');
    fireEvent.click(screen.getByRole('button', { name: '立即前往修改' }));
    expect(onNavigate).toHaveBeenCalledWith('me-profile');
    expect(screen.queryByText('团队视图')).not.toBeInTheDocument();
    expect(screen.queryByText('管理员控制台')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '切换主题' }));
    expect(onToggleDark).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    expect(onLogout).toHaveBeenCalledTimes(1);
    rMem.unmount();

    // Password warning hidden on me-profile route; pending TL does NOT see team menu
    const pendingTl = createTlUser({
      must_change_password: true,
      team: createTeamMembership({ team_role: 'tl', join_status: 'pending' }),
    });
    const rPendingTl = renderWithProviders(
      <AppShell
        user={pendingTl}
        route="me-profile"
        onNavigate={onNavigate}
        onLogout={onLogout}
        dark
        onToggleDark={onToggleDark}
      >
        <div>profile</div>
      </AppShell>,
    );
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.queryByText('团队视图')).not.toBeInTheDocument();
    expect(screen.getByTitle('切换浅色模式')).toBeInTheDocument();
    rPendingTl.unmount();

    // 3. Active TL + Admin combined in en-US locale
    const adminTl = createAdminUser({
      team: createTeamMembership({ team_role: 'tl', join_status: 'active' }),
    });
    renderWithProviders(
      <AppShell
        user={adminTl}
        route="admin-overview"
        onNavigate={onNavigate}
        onLogout={onLogout}
        dark={false}
        onToggleDark={onToggleDark}
      >
        <div>admin</div>
      </AppShell>,
      { locale: 'en-US' },
    );
    expect(screen.getByText('Team View')).toBeInTheDocument();
    expect(screen.queryByText('Team View (Read-Only)')).not.toBeInTheDocument();
    expect(screen.queryByText('只读')).not.toBeInTheDocument();
    expect(screen.queryByText('Team Keys')).not.toBeInTheDocument();
    expect(screen.queryByText('Pool Health')).not.toBeInTheDocument();
    expect(screen.getByText('Admin Console')).toBeInTheDocument();
    expect(screen.getByText('Global Overview')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Sign out' })).toBeInTheDocument();
  });

  it('debounces hover/focus prefetch, supports mobile drawer open/Esc/Tab/backdrop/actions & opens CommandPalette', () => {
    vi.useFakeTimers();
    const onNavigate = vi.fn();
    const onPrefetch = vi.fn();
    const onLogout = vi.fn();

    const { unmount } = renderWithProviders(
      <AppShell
        user={createMemberUser()}
        route="me-dashboard"
        onNavigate={onNavigate}
        onPrefetch={onPrefetch}
        onLogout={onLogout}
        dark={false}
        onToggleDark={() => {}}
      >
        <div>content</div>
      </AppShell>,
    );

    const keysBtn = screen.getByRole('button', { name: '我的 API Key' });
    const usageBtn = screen.getByRole('button', { name: '调用明细与错误诊断' });
    // Hover and leave before 130ms -> cancelled; hover A then immediately hover B replaces timer
    fireEvent.mouseEnter(keysBtn);
    vi.advanceTimersByTime(60);
    fireEvent.mouseEnter(usageBtn);
    vi.advanceTimersByTime(40);
    fireEvent.mouseLeave(usageBtn);
    vi.advanceTimersByTime(150);
    expect(onPrefetch).not.toHaveBeenCalled();

    // Focus for >=130ms -> prefetches
    fireEvent.focus(keysBtn);
    vi.advanceTimersByTime(140);
    expect(onPrefetch).toHaveBeenCalledWith('me-keys');

    // Click cancels pending prefetch & navigates
    fireEvent.mouseEnter(keysBtn);
    fireEvent.click(keysBtn);
    vi.advanceTimersByTime(200);
    expect(onPrefetch).toHaveBeenCalledTimes(1);
    expect(onNavigate).toHaveBeenCalledWith('me-keys');

    // Open CommandPalette via header search button
    fireEvent.click(screen.getByRole('button', { name: '打开快速跳转面板' }));
    expect(screen.getByRole('dialog', { name: '快速跳转命令面板' })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog', { name: '快速跳转命令面板' })).not.toBeInTheDocument();

    // Open mobile drawer
    const openMenuBtn = screen.getByRole('button', { name: '打开导航' });
    openMenuBtn.focus();
    fireEvent.click(openMenuBtn);
    const drawer = screen.getByRole('dialog', { name: '导航菜单' });
    expect(modalStack).toHaveLength(1);

    // Tab trap, non-Esc key, non-top modal Esc & IME Escape ignored inside drawer
    fireEvent.keyDown(window, { key: 'Tab' });
    fireEvent.keyDown(window, { key: 'a' });
    fireEvent.keyDown(window, { key: 'Escape', isComposing: true });
    const aboveDrawer = Symbol('above-drawer');
    modalStack.push(aboveDrawer);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.getByRole('dialog', { name: '导航菜单' })).toBeInTheDocument();
    modalStack.pop();

    // Clicking inside drawer body stops propagation; clicking logo navigates & closes drawer
    fireEvent.click(drawer.querySelector('aside')!);
    expect(screen.getByRole('dialog', { name: '导航菜单' })).toBeInTheDocument();
    fireEvent.click(within(drawer).getByText('OpenAI Gateway'));
    expect(onNavigate).toHaveBeenCalledWith('status');
    expect(screen.queryByRole('dialog', { name: '导航菜单' })).not.toBeInTheDocument();

    // Reopen drawer and close via backdrop click; drag from inside to backdrop must NOT close
    fireEvent.click(openMenuBtn);
    const drawer2 = screen.getByRole('dialog', { name: '导航菜单' });
    fireEvent.mouseDown(drawer2.querySelector('aside')!);
    fireEvent.click(drawer2);
    expect(screen.getByRole('dialog', { name: '导航菜单' })).toBeInTheDocument();

    fireEvent.mouseDown(drawer2);
    fireEvent.click(drawer2);
    expect(screen.queryByRole('dialog', { name: '导航菜单' })).not.toBeInTheDocument();

    // Empty focusables fallback focuses drawer aside directly; detached prevActive & externally cleared stack stay safe
    const tempTrigger = document.createElement('button');
    document.body.appendChild(tempTrigger);
    tempTrigger.focus();
    const qsaSpy = vi
      .spyOn(HTMLElement.prototype, 'querySelectorAll')
      .mockReturnValueOnce([] as unknown as NodeListOf<Element>);
    fireEvent.click(openMenuBtn);
    qsaSpy.mockRestore();
    const drawerEmpty = screen.getByRole('dialog', { name: '导航菜单' });
    expect(document.activeElement).toBe(drawerEmpty.querySelector('aside'));
    tempTrigger.remove();
    modalStack.length = 0; // simulate external stack reset before drawer closes
    fireEvent.click(within(drawerEmpty).getByRole('button', { name: '关闭导航' }));
    expect(screen.queryByRole('dialog', { name: '导航菜单' })).not.toBeInTheDocument();

    // Reopen drawer and close via X button & Escape (restore focus to openMenuBtn)
    openMenuBtn.focus();
    fireEvent.click(openMenuBtn);
    fireEvent.click(
      within(screen.getByRole('dialog', { name: '导航菜单' })).getByRole('button', { name: '关闭导航' }),
    );
    expect(screen.queryByRole('dialog', { name: '导航菜单' })).not.toBeInTheDocument();

    fireEvent.click(openMenuBtn);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog', { name: '导航菜单' })).not.toBeInTheDocument();
    expect(document.activeElement).toBe(openMenuBtn);

    // Reopen drawer and click logout inside drawer
    fireEvent.click(openMenuBtn);
    fireEvent.click(
      within(screen.getByRole('dialog', { name: '导航菜单' })).getByRole('button', { name: '退出登录' }),
    );
    expect(onLogout).toHaveBeenCalledTimes(1);

    // Leave a pending prefetch timer active on unmount to cover cleanup
    fireEvent.mouseEnter(keysBtn);
    unmount();

    // Hover without onPrefetch prop is a safe no-op
    const rNoPrefetch = renderWithProviders(
      <AppShell
        user={null}
        route="status"
        onNavigate={onNavigate}
        onLogout={onLogout}
        dark={false}
        onToggleDark={() => {}}
      >
        <div>anon</div>
      </AppShell>,
    );
    fireEvent.mouseEnter(screen.getByRole('button', { name: '通道状态监控' }));
    rNoPrefetch.unmount();
  });
});

describe('App.tsx: routing, hash compat, theme init, auth guards, RBAC, storage sync & ErrorBoundary', () => {
  it('resolves legacy hash URLs, /status alias, 404 page, popstate & dark theme initialization/persistence', async () => {
    installStandardBackendMock(null);

    // 1. Legacy route-key hash #/status -> replaces to /
    localStorage.setItem('apicloud_theme_v1', 'dark');
    window.history.replaceState(null, '', '/#/status');
    const r1 = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/');
    expect(document.documentElement.classList.contains('dark')).toBe(true);

    // Toggle dark mode off -> persists 'light'
    fireEvent.click(screen.getByRole('button', { name: '切换主题' }));
    expect(document.documentElement.classList.contains('dark')).toBe(false);
    expect(localStorage.getItem('apicloud_theme_v1')).toBe('light');

    // Navigate via popstate to unknown path -> 404 -> click 返回首页
    act(() => {
      window.history.pushState(null, '', '/nonexistent-xyz');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    expect(screen.getByText('未找到请求的页面')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '返回首页' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });

    // /status alias resolves to status
    act(() => {
      window.history.pushState(null, '', '/status');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    expect(screen.getByTestId('page-status')).toBeInTheDocument();
    r1.cleanUnmount();

    // 2. Unknown hash #/unknown-hash-xyz falls back to pathname '/' (StatusPage)
    window.history.replaceState(null, '', '/#/unknown-hash-xyz');
    const rBadHash = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });
    rBadHash.cleanUnmount();

    // 3. Legacy path hash #/admin/users (not a route key, matches PATH_TO_ROUTE via hashAsPath) + explicit light theme
    localStorage.setItem('apicloud_theme_v1', 'light');
    window.history.replaceState(null, '', '/#/admin/users');
    const rHashPath = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    expect(document.documentElement.classList.contains('dark')).toBe(false);
    rHashPath.cleanUnmount();

    // 4. resolveInitialDark degrades cleanly to false when localStorage.getItem throws
    const origGetItem = localStorage.getItem.bind(localStorage);
    const themeThrowSpy = vi.spyOn(localStorage, 'getItem').mockImplementation((key: string) => {
      if (key === 'apicloud_theme_v1') throw new Error('storage blocked');
      return origGetItem(key);
    });
    window.history.replaceState(null, '', '/');
    const rThemeCatch = mountApp();
    themeThrowSpy.mockRestore();
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());
    expect(document.documentElement.classList.contains('dark')).toBe(false);
    rThemeCatch.cleanUnmount();

    // 3. Legacy route-key hash #/register -> /register & matchMedia fallback when no theme stored
    localStorage.removeItem('apicloud_theme_v1');
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      writable: true,
      value: () => ({ matches: true }),
    });
    window.history.replaceState(null, '', '/#/register');
    const r2 = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-register')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/register');
    expect(document.documentElement.classList.contains('dark')).toBe(true);
    // Register -> Login -> Register round-trip
    fireEvent.click(screen.getByRole('button', { name: 'go-login' }));
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'go-register' }));
    await waitFor(() => expect(screen.getByTestId('page-register')).toBeInTheDocument());
    r2.cleanUnmount();
  });

  it('redirects unauthenticated users to /login?redirect=..., validates safe redirect params & handles onboarding join', async () => {
    const member = createMemberUser();
    const { router, setProfile } = installStandardBackendMock(member);

    // Unauthenticated visit to /keys redirects to /login?redirect=%2Fkeys
    window.history.replaceState(null, '', '/keys');
    const app = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/login');
    expect(window.location.search).toBe('?redirect=%2Fkeys');

    // Login as member -> follows safe redirect /keys!
    setStoredToken('tok-member-redirect-1');
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-me-keys')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/keys');

    // Open CodexConfigModal from MemberKeysPage with plaintext key
    fireEvent.click(screen.getByRole('button', { name: 'keys-codex' }));
    expect(await screen.findByRole('dialog', { name: 'Codex CLI 接入指引' })).toBeInTheDocument();
    expect(screen.getByText(/sk-live-secret-key/)).toBeInTheDocument();

    // Logout closes modal, calls /api/v1/auth/logout, clears private snapshot, keeps public snapshot, returns to /
    saveSnapshot('channel-monitor:3h', { range: '3h' });
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });
    expect(screen.queryByRole('dialog', { name: 'Codex CLI 接入指引' })).not.toBeInTheDocument();
    expect(getStoredToken()).toBeNull();
    expect(localStorage.getItem('apicloud_snap_v1:channel-monitor:3h')).toBeTruthy();

    // Unauthorized redirect (?redirect=/admin/users for member) + onboarding flow
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fadmin%2Fusers');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-onboarding-1');
    setProfile(createOnboardingMemberUser());
    fireEvent.click(screen.getByRole('button', { name: 'login-as-onboarding' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-onboarding')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/onboarding');

    // Onboarding user trying to access /keys is forced back to /onboarding
    act(() => {
      window.history.pushState(null, '', '/keys');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => {
      expect(screen.getByTestId('page-onboarding')).toBeInTheDocument();
    });

    // Onboarding user on /dashboard clicking dash-keys is routed to /onboarding (needsTeamOnboarding branch)
    act(() => {
      window.history.pushState(null, '', '/dashboard');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'dash-keys' }));
    await waitFor(() => expect(screen.getByTestId('page-onboarding')).toBeInTheDocument());

    // Onboarding user navigating to /register is bounced back to /onboarding
    act(() => {
      window.history.pushState(null, '', '/register');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-onboarding')).toBeInTheDocument());

    // Pending join_status onJoined keeps user on /onboarding (both updatedProfile & refetchMe pending)
    const pendingProfile = createOnboardingMemberUser({
      team: createTeamMembership({ join_status: 'pending' }),
    });
    setProfile(pendingProfile);
    fireEvent.click(screen.getByRole('button', { name: 'join-pending-profile' }));
    await waitFor(() => expect(screen.getByTestId('page-onboarding')).toBeInTheDocument());

    // Complete onboarding via direct updatedProfile -> navigates to /dashboard
    setProfile(member);
    fireEvent.click(screen.getByRole('button', { name: 'join-with-profile' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/dashboard');

    // Already-authenticated active member visiting /login is bounced back to /dashboard
    act(() => {
      window.history.pushState(null, '', '/login');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Same-user refetch with fresh profile reference triggers postAuthPrefetchedRef dedup guard
    setProfile({ ...member });
    const permSpy = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementationOnce(async () => apiErrorResponse(403, 'TEAM_REQUIRED', 'recheck'));
    await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({ status: 403 });
    permSpy.mockRestore();
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Dashboard callbacks: codex guide (lazy-loaded FE-11), keys, onboarding
    fireEvent.click(screen.getByRole('button', { name: 'dash-codex' }));
    expect(await screen.findByRole('dialog', { name: 'Codex CLI 接入指引' })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'Escape' });
    fireEvent.click(screen.getByRole('button', { name: 'dash-onboarding' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'dash-keys' }));
    await waitFor(() => expect(screen.getByTestId('page-me-keys')).toBeInTheDocument());

    // Hover sidebar link >130ms to trigger App's handlePrefetch -> deterministic wait on fetch router
    router.clearCalls();
    fireEvent.mouseEnter(screen.getByRole('button', { name: '调用明细与错误诊断' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/me/usage')).toHaveLength(1);
    });

    // ProfilePage -> onGoOnboarding bounces active member back to /dashboard
    fireEvent.click(screen.getByRole('button', { name: '个人设置' }));
    await waitFor(() => expect(screen.getByTestId('page-me-profile')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'profile-onboarding' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Member trying to access /admin/users or /team is bounced to /
    act(() => {
      window.history.pushState(null, '', '/admin/users');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());

    // Unauthorized ?redirect=/admin/users and ?redirect=/team/members for regular member fall back to /dashboard
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fadmin%2Fusers');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-member-deny-admin-redir');
    setProfile(member);
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fteam%2Fmembers');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-member-deny-team-redir');
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Safe root redirect (?redirect=/) resolves cleanly to '/' (StatusPage)
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2F');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-member-root-redir');
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());

    // readSafeRedirectParam catch branch when URLSearchParams throws
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fkeys');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    const OrigUSP = globalThis.URLSearchParams;
    vi.stubGlobal(
      'URLSearchParams',
      class {
        constructor() {
          throw new Error('usp broken');
        }
      },
    );
    setStoredToken('tok-usp-catch');
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    vi.stubGlobal('URLSearchParams', OrigUSP);
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Open redirect (?redirect=//evil.com), self redirect (?redirect=/login) & unknown redirect (?redirect=/nope) rejected
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Flogin');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-onboarding-2');
    setProfile(createOnboardingMemberUser());
    fireEvent.click(screen.getByRole('button', { name: 'login-as-onboarding' }));
    await waitFor(() => expect(screen.getByTestId('page-onboarding')).toBeInTheDocument());
    // Complete onboarding via refetchMe (onJoined without profile arg)
    setProfile(member);
    fireEvent.click(screen.getByRole('button', { name: 'join-via-refetch' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    // Admin login with valid ?redirect=/admin/users navigates directly to /admin/users
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fadmin%2Fusers');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-admin-allowed-redir');
    setProfile(createAdminUser());
    fireEvent.click(screen.getByRole('button', { name: 'login-as-admin' }));
    await waitFor(() => expect(screen.getByTestId('page-admin-users')).toBeInTheDocument());

    // Admin visiting /onboarding is bounced to /admin
    act(() => {
      window.history.pushState(null, '', '/onboarding');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument());

    // Admin navigating to an unknown route key falls back to '/' (StatusPage) and tests non-safe redirect target
    fireEvent.click(screen.getByRole('button', { name: 'admin-ov-unknown' }));
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());
    expect(window.location.pathname).toBe('/');
    // Storage logout while on unknown-admin-fallback (pathname === '/') triggers loginUrl === '/login' (no ?redirect)
    localStorage.removeItem(TOKEN_STORAGE_KEY);
    act(() => {
      window.dispatchEvent(new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: null }));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    expect(window.location.search).toBe('');

    // Admin login with rejected redirect (?redirect=/nonexistent-route) goes directly to /admin
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2Fnonexistent-route');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-admin-direct');
    setProfile(createAdminUser());
    fireEvent.click(screen.getByRole('button', { name: 'login-as-admin' }));
    await waitFor(() => expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument());

    // Member login with open redirect (?redirect=//evil.com) rejected -> defaults to /dashboard
    fireEvent.click(screen.getByRole('button', { name: '退出登录' }));
    act(() => {
      window.history.pushState(null, '', '/login?redirect=%2F%2Fevil.com');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    setStoredToken('tok-member-default-dash');
    setProfile(member);
    fireEvent.click(screen.getByRole('button', { name: 'login-as-member' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    app.cleanUnmount();
  });

  it('shows PageSkeleton during authFetching with no flash, preserves session on 503 authError with retry/logout', async () => {
    let resolveAuth!: (res: Response) => void;
    const member = createMemberUser();

    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/public/channel-monitor',
        handler: () => createChannelMonitorResponse(),
      },
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () =>
          new Promise<Response>((res) => {
            resolveAuth = res;
          }),
      },
      { method: 'POST', path: '/api/v1/auth/logout', handler: () => ({ ok: true }) },
      { method: 'GET', path: '/api/v1/me/keys', handler: () => ({ keys: [] }) },
      { method: 'GET', path: '/api/v1/me/groups', handler: () => ({ groups: [] }) },
    ]);

    setStoredToken('tok-loading-skeleton-1');
    window.history.replaceState(null, '', '/keys');
    const r1 = mountApp();

    // While /auth/me is in flight, must render PageSkeleton (not LoginPage or error!)
    await waitFor(() => {
      expect(screen.getByLabelText('正在加载内容')).toHaveAttribute('aria-busy', 'true');
    });
    expect(screen.queryByTestId('page-login')).not.toBeInTheDocument();

    // Resolve with member -> renders MemberKeysPage seamlessly
    resolveAuth(new Response(JSON.stringify(member), { status: 200, headers: { 'content-type': 'application/json' } }));
    await waitFor(() => {
      expect(screen.getByTestId('page-me-keys')).toBeInTheDocument();
    });
    r1.cleanUnmount();

    // Sustained 503 (attempt 1 + retry attempt 2 fail) -> preserves token, renders recovery UI -> retry succeeds
    let sustainedCalls = 0;
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () => {
          sustainedCalls += 1;
          if (sustainedCalls <= 2) {
            return apiErrorResponse(503, 'HTTP_503', 'service unavailable');
          }
          return member;
        },
      },
      { method: 'POST', path: '/api/v1/auth/logout', handler: () => ({ ok: true }) },
    ]);
    setStoredToken('tok-503-sustained-2');
    window.history.replaceState(null, '', '/profile');
    const r2 = mountApp();
    await waitFor(
      () => {
        expect(screen.getByText('会话校验暂时不可用')).toBeInTheDocument();
      },
      { timeout: 3000 },
    );
    expect(getStoredToken()).toBe('tok-503-sustained-2');

    // Click 重试验证 -> recovers ProfilePage without losing token
    fireEvent.click(screen.getByRole('button', { name: '重试验证' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-me-profile')).toBeInTheDocument();
    });
    r2.cleanUnmount();

    // 503 recovery UI -> click 退出重新登录 clears token (even if /auth/logout fails) and routes to /login
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () => apiErrorResponse(503, 'HTTP_503', 'down'),
      },
      {
        method: 'POST',
        path: '/api/v1/auth/logout',
        handler: () => apiErrorResponse(500, 'HTTP_500', 'logout err'),
      },
    ]);
    setStoredToken('tok-503-logout-3');
    window.history.replaceState(null, '', '/dashboard');
    const r3 = mountApp();
    await waitFor(
      () => {
        expect(screen.getByText('会话校验暂时不可用')).toBeInTheDocument();
      },
      { timeout: 3000 },
    );
    fireEvent.click(screen.getByRole('button', { name: '退出重新登录' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    expect(getStoredToken()).toBeNull();
    r3.cleanUnmount();

    // auth-me returning 401 INVALID_TOKEN when removeItem throws exercises App.tsx L382-385 session invalidation path
    const origRemoveItem = localStorage.removeItem.bind(localStorage);
    let blockRemove = true;
    const removeSpy = vi.spyOn(localStorage, 'removeItem').mockImplementation((key: string) => {
      if (blockRemove && key === TOKEN_STORAGE_KEY) {
        blockRemove = false; // fail once inside apiFetch so App.tsx catch runs isSessionInvalidError cleanup
        throw new Error('storage locked');
      }
      return origRemoveItem(key);
    });
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () => apiErrorResponse(401, 'INVALID_TOKEN', 'expired'),
      },
    ]);
    setStoredToken('tok-401-boot');
    window.history.replaceState(null, '', '/onboarding');
    const r4 = mountApp();
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    removeSpy.mockRestore();
    expect(getStoredToken()).toBeNull();
    r4.cleanUnmount();

    // handleLogout without token on 503 recovery UI skips POST /auth/logout
    const logoutMock = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () => {
          throw 'non-error-throwable';
        },
      },
      { method: 'POST', path: '/api/v1/auth/logout', handler: () => ({ ok: true }) },
    ]);
    setStoredToken('tok-nonerr-503');
    window.history.replaceState(null, '', '/dashboard');
    const rNonErr = mountApp();
    await waitFor(
      () => {
        expect(screen.getByText('服务端暂时无响应，您的登录态已保留。')).toBeInTheDocument();
      },
      { timeout: 3000 },
    );
    localStorage.removeItem(TOKEN_STORAGE_KEY);
    fireEvent.click(screen.getByRole('button', { name: '退出重新登录' }));
    await waitFor(() => expect(screen.getByTestId('page-login')).toBeInTheDocument());
    expect(logoutMock.router.callsFor('/api/v1/auth/logout')).toHaveLength(0);
    rNonErr.cleanUnmount();

    // In-flight auth-me race guard (R2-075): token swapped before old /auth/me resolves (200) or rejects (401)
    let resolveRace!: (res: Response) => void;
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () =>
          new Promise<Response>((res) => {
            resolveRace = res;
          }),
      },
    ]);
    setStoredToken('tok-race-old');
    window.history.replaceState(null, '', '/dashboard');
    const r5 = mountApp();
    await waitFor(() => expect(resolveRace).toBeTypeOf('function'));
    // Token replaced mid-flight before stale 200 arrives
    setStoredToken('tok-race-new');
    resolveRace(
      new Response(JSON.stringify(member), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    await waitFor(() => {
      expect(getStoredToken()).toBe('tok-race-new');
      expect(localStorage.getItem('apicloud_snap_v1:auth-me')).toBeNull();
    });
    r5.cleanUnmount();

    // Same race when stale /auth/me fails with 401 after token was replaced -> must NOT wipe new token
    let resolveRaceErr!: (res: Response) => void;
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/auth/me',
        handler: () =>
          new Promise<Response>((res) => {
            resolveRaceErr = res;
          }),
      },
    ]);
    setStoredToken('tok-race-err-old');
    window.history.replaceState(null, '', '/dashboard');
    const r6 = mountApp();
    await waitFor(() => expect(resolveRaceErr).toBeTypeOf('function'));
    setStoredToken('tok-race-err-new');
    resolveRaceErr(apiErrorResponse(401, 'INVALID_TOKEN', 'stale expired'));
    await waitFor(() => {
      expect(getStoredToken()).toBe('tok-race-err-new');
    });
    r6.cleanUnmount();
  });

  it('covers TL all 5 portal tabs, Admin all 9 console routes, global 401/403 handlers & cross-tab storage sync', async () => {
    const admin = createAdminUser({
      team: createTeamMembership({ team_role: 'tl', join_status: 'active', team_id: 10 }),
    });
    const { setProfile } = installStandardBackendMock(admin);

    setStoredToken('tok-admin-all-routes');
    saveMatchingAuthSnapshot(admin, 'tok-admin-all-routes');
    window.history.replaceState(null, '', '/login?redirect=%2Fadmin%2Fusers');
    const app = mountApp();

    // Already authenticated admin visiting /login is redirected to /admin
    await waitFor(() => {
      expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument();
    });
    expect(window.location.pathname).toBe('/admin');

    // Click admin-overview callback -> admin-accounts -> accounts-settings -> admin-settings
    fireEvent.click(screen.getByRole('button', { name: 'admin-ov-accounts' }));
    await waitFor(() => expect(screen.getByTestId('page-admin-accounts')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'accounts-settings' }));
    await waitFor(() => expect(screen.getByTestId('page-admin-settings')).toBeInTheDocument());

    // Visit remaining admin, member & team routes via sidebar buttons
    const navAssertions: Array<[string, string]> = [
      ['团队与 TL 管理', 'page-admin-teams'],
      ['用户与额度', 'page-admin-users'],
      ['全局 API Key', 'page-admin-keys'],
      ['分组策略', 'page-admin-groups'],
      ['代理与出口 IP', 'page-admin-proxies'],
      ['全局日志与审计', 'page-admin-logs'],
      ['调用明细与错误诊断', 'page-me-usage'],
      ['个人设置', 'page-me-profile'],
      ['团队总览', 'page-team-overview'],
      ['团队成员', 'page-team-members'],
      ['团队调用与错误', 'page-team-logs'],
    ];
    for (const [label, testId] of navAssertions) {
      fireEvent.click(screen.getByRole('button', { name: label }));
      await waitFor(() => {
        expect(screen.getByTestId(testId)).toBeInTheDocument();
      });
    }

    // Global 403 permission-changed handler (R2-156): demote admin -> member -> bounces from /admin to /
    fireEvent.click(screen.getByRole('button', { name: '全局概览' }));
    await waitFor(() => expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument());
    setProfile(createMemberUser());
    const fetch403Spy = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementationOnce(async () => apiErrorResponse(403, 'ADMIN_REQUIRED', 'demoted'));
    await expect(apiFetch('/api/v1/admin/overview')).rejects.toMatchObject({ status: 403 });
    fetch403Spy.mockRestore();
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });

    // Cross-tab storage event: unrelated key ignored; token removal logs out protected route (R2-077)
    fireEvent.click(screen.getByRole('button', { name: '我的 API Key' }));
    await waitFor(() => expect(screen.getByTestId('page-me-keys')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'keys-codex' }));
    expect(screen.getByRole('dialog', { name: 'Codex CLI 接入指引' })).toBeInTheDocument();

    // Unrelated storage key does not affect session
    act(() => {
      window.dispatchEvent(new StorageEvent('storage', { key: 'other_key' }));
    });
    expect(screen.getByTestId('page-me-keys')).toBeInTheDocument();

    // Token removed in another tab -> closes CodexConfigModal & redirects to /login
    localStorage.removeItem(TOKEN_STORAGE_KEY);
    act(() => {
      window.dispatchEvent(new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: null }));
    });
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    expect(screen.queryByRole('dialog', { name: 'Codex CLI 接入指引' })).not.toBeInTheDocument();

    // Cross-tab token switch to another user triggers auth-me revalidation
    const tl = createTlUser();
    setProfile(tl);
    setStoredToken('tok-tl-login');
    window.history.replaceState(null, '', '/login?redirect=%2Fteam%2Fmembers');
    fireEvent.click(screen.getByRole('button', { name: 'login-as-tl' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-team-members')).toBeInTheDocument();
    });

    // Global 401 handler on protected route clears session and redirects to /login
    const fetch401Spy = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementationOnce(async () => apiErrorResponse(401, 'INVALID_TOKEN', 'expired'));
    await expect(apiFetch('/api/v1/team/10/members')).rejects.toMatchObject({ status: 401 });
    fetch401Spy.mockRestore();
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });

    // Cross-tab new token login from another tab refreshes auth-me
    setProfile(createAdminUser());
    localStorage.setItem(TOKEN_STORAGE_KEY, 'tok-tab-b-admin');
    act(() => {
      window.dispatchEvent(
        new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: 'tok-tab-b-admin' }),
      );
    });
    await waitFor(() => {
      expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument();
    });

    // Global 401 & cross-tab storage token removal on public route ('/') stay on '/' without redirecting to /login
    fireEvent.click(screen.getByRole('button', { name: '通道状态监控' }));
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());
    setStoredToken('tok-pub-401'); // reset unauthorizedPending guard so 401 handler fires immediately
    const fetchPub401Spy = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementationOnce(async () => apiErrorResponse(401, 'INVALID_TOKEN', 'expired on public'));
    await expect(apiFetch('/api/v1/me/dashboard')).rejects.toMatchObject({ status: 401 });
    fetchPub401Spy.mockRestore();
    expect(screen.getByTestId('page-status')).toBeInTheDocument();

    setStoredToken('tok-pub-storage');
    localStorage.removeItem(TOKEN_STORAGE_KEY);
    act(() => {
      window.dispatchEvent(new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: null }));
    });
    expect(screen.getByTestId('page-status')).toBeInTheDocument();

    app.cleanUnmount();
  });

  it('catches runtime render errors (including empty message), reload button & ChunkLoadError in PageErrorBoundary', async () => {
    installStandardBackendMock(null);
    const consoleErrSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    // 1. Runtime render error with empty message -> shows fallback hint + reload & retry buttons
    faultState.statusThrow = new Error('');
    window.history.replaceState(null, '', '/');
    const r1 = mountApp();

    await waitFor(() => {
      expect(screen.getByText('页面渲染遇到意外错误')).toBeInTheDocument();
    });
    expect(screen.getByText('请尝试重试或刷新页面。')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '重试当前页' })).toBeInTheDocument();
    // Click 刷新页面 executes window.location.reload() (jsdom logs Not implemented without throwing)
    fireEvent.click(screen.getByRole('button', { name: '刷新页面' }));

    faultState.statusThrow = null;
    fireEvent.click(screen.getByRole('button', { name: '重试当前页' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-status')).toBeInTheDocument();
    });
    r1.cleanUnmount();

    // 2. ChunkLoadError -> hides retry button, shows new version message, recovers on route change (resetKey)
    faultState.statusThrow = new Error('Failed to fetch dynamically imported module: StatusPage.js');
    window.history.replaceState(null, '', '/');
    const r2 = mountApp();
    await waitFor(() => {
      expect(screen.getByText('检测到应用已发布新版本')).toBeInTheDocument();
    });
    expect(screen.queryByRole('button', { name: '重试当前页' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: '刷新页面' })).toBeInTheDocument();

    // Navigating to /login changes resetKey and resets PageErrorBoundary automatically
    faultState.statusThrow = null;
    fireEvent.click(screen.getByRole('button', { name: '登录' }));
    await waitFor(() => {
      expect(screen.getByTestId('page-login')).toBeInTheDocument();
    });
    r2.cleanUnmount();
    consoleErrSpy.mockRestore();
  });

  it('hydrates cold-boot QueryClient from matching auth snapshot and treats initialDataUpdatedAt as stale (0)', async () => {
    // Isolate a fresh App module instance so the module-level QueryClient evaluates initialData & initialDataUpdatedAt
    vi.resetModules();
    const freshClient = await import('../../api/client');
    const freshPrefetch = await import('../../utils/prefetch');
    vi.spyOn(freshPrefetch.pageLoaders, 'adminOverview').mockImplementation(
      () => Promise.resolve({ AdminOverviewPage: StubAdminOverviewPage }) as never,
    );
    vi.spyOn(freshPrefetch.pageLoaders, 'status').mockImplementation(
      () => Promise.resolve({ StatusPage: StubStatusPage }) as never,
    );

    const admin = createAdminUser();
    const { router } = installStandardBackendMock(admin);
    freshClient.setStoredToken('tok-cold-boot-snap');
    freshClient.saveMatchingAuthSnapshot(admin, 'tok-cold-boot-snap');
    window.history.replaceState(null, '', '/admin');

    const { App: FreshApp } = await import('../../App');
    const view = render(<FreshApp />);
    await waitFor(() => {
      expect(screen.getByTestId('page-admin-overview')).toBeInTheDocument();
    });
    // Because initialDataUpdatedAt returns 0 (stale), /api/v1/auth/me MUST immediately revalidate in background
    await waitFor(() => {
      expect(router.callsFor('/api/v1/auth/me').length).toBeGreaterThanOrEqual(1);
    });
    view.unmount();
  });

  it('FE-01/FE-09/FE-10: ignores stale-token onJoined, keeps onCheckApproval lightweight without joinable-teams refetch, and syncs reactive hasToken on public storage login', async () => {
    const onboardingUser = createOnboardingMemberUser({
      team: createTeamMembership({ join_status: 'pending' }),
    });
    const activeUser = createMemberUser();
    const { router, setProfile } = installStandardBackendMock(onboardingUser);
    router.get('/api/v1/teams/joinable', () => ({ teams: [] }));

    // 1. Start unauthenticated on public route '/' (codexModal closed -> verifies explicit setHasToken(true) on storage login, FE-10)
    window.history.replaceState(null, '', '/');
    const app = mountApp();
    await waitFor(() => expect(screen.getByTestId('page-status')).toBeInTheDocument());
    expect(router.callsFor('/api/v1/auth/me')).toHaveLength(0);

    // Another tab logs in and writes token to localStorage -> storage event must flip reactive hasToken=true and fetch /auth/me
    setStoredToken('tok-cross-tab-login');
    act(() => {
      window.dispatchEvent(
        new StorageEvent('storage', { key: TOKEN_STORAGE_KEY, newValue: 'tok-cross-tab-login' }),
      );
    });
    await waitFor(() => expect(router.callsFor('/api/v1/auth/me').length).toBeGreaterThanOrEqual(1));

    // Navigate to /onboarding as pending user
    act(() => {
      window.history.pushState(null, '', '/onboarding');
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(screen.getByTestId('page-onboarding')).toBeInTheDocument());

    // 2. FE-01: onJoined with stale reqToken must be ignored (stays on /onboarding, does not navigate)
    fireEvent.click(screen.getByRole('button', { name: 'join-with-stale-token' }));
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByTestId('page-onboarding')).toBeInTheDocument();

    // 3. FE-09: onCheckApproval while still pending only calls /auth/me and never refetches joinable-teams
    router.clearCalls();
    fireEvent.click(screen.getByRole('button', { name: 'check-approval' }));
    await waitFor(() => expect(router.callsFor('/api/v1/auth/me')).toHaveLength(1));
    expect(router.callsFor('/api/v1/teams/joinable')).toHaveLength(0);
    expect(screen.getByTestId('page-onboarding')).toBeInTheDocument();

    // When backend approves user, onCheckApproval navigates to /dashboard
    setProfile(activeUser);
    fireEvent.click(screen.getByRole('button', { name: 'check-approval' }));
    await waitFor(() => expect(screen.getByTestId('page-me-dashboard')).toBeInTheDocument());

    app.cleanUnmount();
  });

  it('FE-02: hover prefetching admin-teams while on admin-users does not abort when switching mode="users" -> mode="teams"', async () => {
    const { QueryClient, QueryClientProvider } = await import('@tanstack/react-query');
    const { ToastProvider } = await import('../../components/ToastProvider');
    const { AdminTeamsUsersPage } = await import('../../pages/AdminTeamsUsersPage');
    const { prefetchRouteData } = await import('../../utils/prefetch');

    let groupsCalls = 0;
    let groupsAborted = 0;
    let resolveGroups!: (res: Response) => void;

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/users', handler: { users: [] } },
      { method: 'GET', path: '/api/v1/admin/teams', handler: { teams: [] } },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: (ctx) => {
          groupsCalls += 1;
          ctx.init?.signal?.addEventListener('abort', () => {
            groupsAborted += 1;
          });
          return new Promise<Response>((r) => {
            resolveGroups = r;
          });
        },
      },
    ]);

    setStoredToken('tok-hover-admin');
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    });

    const view = render(
      <QueryClientProvider client={qc}>
        <ToastProvider>
          <AdminTeamsUsersPage key="users" mode="users" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    await waitFor(() => expect(router.callsFor('/api/v1/admin/users')).toHaveLength(1));

    // Hover "团队与 TL 管理" triggers prefetch for admin-teams (in-flight GET /admin/groups)
    prefetchRouteData(qc, 'admin-teams', createAdminUser());
    await waitFor(() => expect(groupsCalls).toBe(1));
    expect(groupsAborted).toBe(0);

    // Immediately click to switch to mode="teams" (unmounting old mode="users" instance via key)
    view.rerender(
      <QueryClientProvider client={qc}>
        <ToastProvider>
          <AdminTeamsUsersPage key="teams" mode="teams" />
        </ToastProvider>
      </QueryClientProvider>,
    );

    // Must NOT abort in-flight prefetch and must NOT fire a duplicate request
    expect(groupsAborted).toBe(0);
    expect(groupsCalls).toBe(1);

    await act(async () => {
      resolveGroups(
        new Response(JSON.stringify({ groups: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    await waitFor(() => expect(qc.getQueryState(['admin-groups'])?.status).toBe('success'));
    expect(groupsCalls).toBe(1);
    expect(groupsAborted).toBe(0);
    view.unmount();
  });

  it('FE-11 (CR Major-3): isolates lazy CodexConfigModal ChunkLoadError in local ModalErrorBoundary without unmounting underlying page', async () => {
    const consoleErrSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      // Case 1: ChunkLoadError shows update prompt, preserves underlying MemberKeysPage, and allows closing modal
      vi.resetModules();
      const freshClient = await import('../../api/client');
      const freshPrefetch = await import('../../utils/prefetch');
      vi.spyOn(freshPrefetch.pageLoaders, 'memberKeys').mockImplementation(
        () => Promise.resolve({ MemberKeysPage: StubMemberKeysPage }) as never,
      );
      vi.spyOn(freshPrefetch.pageLoaders, 'status').mockImplementation(
        () => Promise.resolve({ StatusPage: StubStatusPage }) as never,
      );
      const freshAppMod = await import('../../App');
      vi.spyOn(freshAppMod.modalLoaders, 'codexConfig').mockRejectedValueOnce(
        new Error('Failed to fetch dynamically imported module: CodexConfigModal.js'),
      );

      const member = createMemberUser();
      installStandardBackendMock(member);
      freshClient.setStoredToken('tok-modal-chunk-err');
      freshClient.saveMatchingAuthSnapshot(member, 'tok-modal-chunk-err');
      window.history.replaceState(null, '', '/keys');

      const v1 = render(<freshAppMod.App />);
      await waitFor(() => expect(screen.getByTestId('page-me-keys')).toBeInTheDocument());

      fireEvent.click(screen.getByRole('button', { name: 'keys-codex' }));
      const errDialog = await screen.findByRole('dialog', { name: '接入配置弹窗加载失败' });
      expect(errDialog).toHaveTextContent('检测到应用已发布新版本');
      // Underlying MemberKeysPage MUST stay mounted so newly generated plaintext API key is never lost
      expect(screen.getByTestId('page-me-keys')).toBeInTheDocument();
      fireEvent.click(within(errDialog).getByRole('button', { name: '刷新页面' }));
      const closeButtons = within(errDialog).getAllByRole('button', { name: '关闭' });
      fireEvent.click(closeButtons[closeButtons.length - 1]);
      await waitFor(() =>
        expect(screen.queryByRole('dialog', { name: '接入配置弹窗加载失败' })).not.toBeInTheDocument(),
      );
      expect(screen.getByTestId('page-me-keys')).toBeInTheDocument();
      v1.unmount();

      // Case 2: Non-chunk modal error with empty message renders generic fallback text
      vi.resetModules();
      const freshClient2 = await import('../../api/client');
      const freshPrefetch2 = await import('../../utils/prefetch');
      vi.spyOn(freshPrefetch2.pageLoaders, 'memberKeys').mockImplementation(
        () => Promise.resolve({ MemberKeysPage: StubMemberKeysPage }) as never,
      );
      const freshAppMod2 = await import('../../App');
      vi.spyOn(freshAppMod2.modalLoaders, 'codexConfig').mockRejectedValueOnce(new Error(''));
      installStandardBackendMock(member);
      freshClient2.setStoredToken('tok-modal-generic-err');
      freshClient2.saveMatchingAuthSnapshot(member, 'tok-modal-generic-err');
      window.history.replaceState(null, '', '/keys');

      const v2 = render(<freshAppMod2.App />);
      await waitFor(() => expect(screen.getByTestId('page-me-keys')).toBeInTheDocument());
      fireEvent.click(screen.getByRole('button', { name: 'keys-codex' }));
      const errDialog2 = await screen.findByRole('dialog', { name: '接入配置弹窗加载失败' });
      expect(errDialog2).toHaveTextContent('加载接入配置弹窗失败');
      expect(errDialog2).toHaveTextContent('请关闭弹窗后重试，或刷新页面。');
      v2.unmount();
    } finally {
      consoleErrSpy.mockRestore();
    }
  });
});
