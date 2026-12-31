import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import {
  Activity,
  AlertTriangle,
  BarChart3,
  KeyRound,
  Layers,
  LayoutDashboard,
  LogIn,
  LogOut,
  Menu,
  Moon,
  Network,
  ScrollText,
  Search,
  Server,
  Settings,
  Shield,
  Sun,
  UserCircle,
  UserPlus,
  Users,
  X,
} from 'lucide-react';
import { useI18n, type I18nKey } from '../i18n';
import type { UserProfile } from '../types';
import { CommandPalette, type CommandItem } from '../components/CommandPalette';
import {
  getFocusableElements,
  isImeComposing,
  lockBodyScroll,
  modalStack,
  trapFocusOnTab,
} from '../components/ModalDialog';

export interface NavItem {
  id: string;
  labelKey: I18nKey;
  sectionKey: I18nKey;
  icon: ReactNode;
}

interface AppShellProps {
  user: UserProfile | null;
  route: string;
  onNavigate: (r: string) => void;
  onPrefetch?: (r: string) => void;
  onLogout: () => void;
  dark: boolean;
  onToggleDark: () => void;
  children: ReactNode;
}

export function AppShell({
  user,
  route,
  onNavigate,
  onPrefetch,
  onLogout,
  dark,
  onToggleDark,
  children,
}: AppShellProps) {
  const { t } = useI18n();
  const [mobileOpen, setMobileOpen] = useState(false);
  const mobileDrawerRef = useRef<HTMLElement | null>(null);
  const backdropMouseDownRef = useRef(false);
  const prefetchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const schedulePrefetch = useCallback(
    (targetRoute: string) => {
      if (!onPrefetch) return;
      if (prefetchTimerRef.current) clearTimeout(prefetchTimerRef.current);
      prefetchTimerRef.current = setTimeout(() => {
        onPrefetch(targetRoute);
        prefetchTimerRef.current = null;
      }, 130);
    },
    [onPrefetch],
  );

  const cancelPrefetch = useCallback(() => {
    if (prefetchTimerRef.current) {
      clearTimeout(prefetchTimerRef.current);
      prefetchTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    return () => {
      if (prefetchTimerRef.current) clearTimeout(prefetchTimerRef.current);
    };
  }, []);

  useEffect(() => {
    if (!mobileOpen) return;
    const token = Symbol('mobile-drawer');
    modalStack.push(token);
    const unlockScroll = lockBodyScroll();
    const prevActive = document.activeElement as HTMLElement | null;
    const focusables = getFocusableElements(mobileDrawerRef.current);
    if (focusables[0]) {
      focusables[0].focus();
    } else {
      mobileDrawerRef.current?.focus();
    }
    const onKeyDown = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (modalStack[modalStack.length - 1] !== token) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        setMobileOpen(false);
      } else if (e.key === 'Tab') {
        trapFocusOnTab(e, mobileDrawerRef.current);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      unlockScroll();
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      if (prevActive && prevActive.isConnected) {
        prevActive.focus();
      }
    };
  }, [mobileOpen]);

  const isAdmin = user?.role === 'admin';
  const isTeamLead = Boolean(
    user?.team && user.team.join_status === 'active' && user.team.team_role === 'tl',
  );

  const sections: Array<{ titleKey: I18nKey; items: NavItem[] }> = [
    {
      titleKey: 'navPublic',
      items: [
        { id: 'status', labelKey: 'navStatus', sectionKey: 'navPublic', icon: <Activity className="w-4 h-4" /> },
      ],
    },
  ];

  if (user) {
    sections.push({
      titleKey: 'navMember',
      items: [
        { id: 'me-dashboard', labelKey: 'navOverview', sectionKey: 'navMember', icon: <LayoutDashboard className="w-4 h-4" /> },
        { id: 'me-keys', labelKey: 'navApiKeys', sectionKey: 'navMember', icon: <KeyRound className="w-4 h-4" /> },
        { id: 'me-usage', labelKey: 'navUsageErrors', sectionKey: 'navMember', icon: <BarChart3 className="w-4 h-4" /> },
        { id: 'me-profile', labelKey: 'navProfile', sectionKey: 'navMember', icon: <UserCircle className="w-4 h-4" /> },
      ],
    });
  }

  if (isTeamLead) {
    sections.push({
      titleKey: 'navTeam',
      items: [
        { id: 'team-overview', labelKey: 'navTeamOverview', sectionKey: 'navTeam', icon: <LayoutDashboard className="w-4 h-4" /> },
        { id: 'team-members', labelKey: 'navTeamMembers', sectionKey: 'navTeam', icon: <Users className="w-4 h-4" /> },
        { id: 'team-logs', labelKey: 'navTeamLogs', sectionKey: 'navTeam', icon: <ScrollText className="w-4 h-4" /> },
      ],
    });
  }

  if (isAdmin) {
    sections.push({
      titleKey: 'navAdmin',
      items: [
        { id: 'admin-overview', labelKey: 'navAdminOverview', sectionKey: 'navAdmin', icon: <Shield className="w-4 h-4" /> },
        { id: 'admin-teams', labelKey: 'navAdminTeams', sectionKey: 'navAdmin', icon: <Users className="w-4 h-4" /> },
        { id: 'admin-users', labelKey: 'navAdminUsers', sectionKey: 'navAdmin', icon: <UserCircle className="w-4 h-4" /> },
        { id: 'admin-keys', labelKey: 'navAdminKeys', sectionKey: 'navAdmin', icon: <KeyRound className="w-4 h-4" /> },
        { id: 'admin-accounts', labelKey: 'navAdminAccounts', sectionKey: 'navAdmin', icon: <Server className="w-4 h-4" /> },
        { id: 'admin-groups', labelKey: 'navAdminGroups', sectionKey: 'navAdmin', icon: <Layers className="w-4 h-4" /> },
        { id: 'admin-proxies', labelKey: 'navAdminProxies', sectionKey: 'navAdmin', icon: <Network className="w-4 h-4" /> },
        { id: 'admin-settings', labelKey: 'navAdminSettings', sectionKey: 'navAdmin', icon: <Settings className="w-4 h-4" /> },
        { id: 'admin-logs', labelKey: 'navAdminLogs', sectionKey: 'navAdmin', icon: <ScrollText className="w-4 h-4" /> },
      ],
    });
  }

  const commandItems: CommandItem[] = sections.flatMap((s) =>
    s.items.map((it) => ({
      id: it.id,
      label: t(it.labelKey),
      section: t(s.titleKey),
      route: it.id,
    })),
  );

  const activeBreadcrumb = (() => {
    for (const sec of sections) {
      const hit = sec.items.find((it) => it.id === route);
      if (hit) {
        return `${t(sec.titleKey)} / ${t(hit.labelKey)}`;
      }
    }
    return null;
  })();

  const openCommandPalette = () => {
    window.dispatchEvent(new CustomEvent('apicloud:open-command-palette'));
  };

  const navContent = (
    <div className="flex flex-col h-full">
      <div className="h-15 px-3.5 flex items-center justify-between border-b border-[var(--border-hairline)]">
        <button
          type="button"
          onClick={() => {
            onNavigate('status');
            setMobileOpen(false);
          }}
          className="flex items-center gap-2 cursor-pointer group min-w-0"
        >
          <img
            src="/favicon.svg"
            alt="APICloud"
            className="w-8 h-8 rounded-[11px] shrink-0 shadow-xs transition-transform duration-200 ease-out group-hover:scale-[1.03]"
          />
          <div className="text-left leading-tight min-w-0">
            <div className="font-semibold text-[15px] tracking-tight text-[var(--text-primary)] truncate">
              {t('appTitle')}
            </div>
            <div className="text-[11px] text-[var(--text-tertiary)] truncate">OpenAI Gateway</div>
          </div>
        </button>
        <button
          type="button"
          aria-label="关闭导航"
          onClick={() => setMobileOpen(false)}
          className="lg:hidden p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] transition-colors shrink-0"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <nav aria-label="主导航" className="flex-1 overflow-y-auto px-2.5 py-3.5 flex flex-col gap-4">
        {sections.map((sec) => (
          <div key={sec.titleKey} className="flex flex-col gap-0.5">
            <div className="px-2.5 pb-1 flex items-center justify-between text-[12px] font-medium text-[var(--text-tertiary)]">
              <span className="truncate">{t(sec.titleKey)}</span>
            </div>
            {sec.items.map((item) => {
              const active = route === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  aria-current={active ? 'page' : undefined}
                  title={t(item.labelKey)}
                  onMouseEnter={() => schedulePrefetch(item.id)}
                  onMouseLeave={cancelPrefetch}
                  onFocus={() => schedulePrefetch(item.id)}
                  onBlur={cancelPrefetch}
                  onClick={() => {
                    cancelPrefetch();
                    onNavigate(item.id);
                    setMobileOpen(false);
                  }}
                  className={`w-full px-2.5 py-2 rounded-full flex items-center gap-2 text-[13px] whitespace-nowrap transition-colors duration-150 cursor-pointer ${
                    active
                      ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] font-semibold'
                      : 'font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-surface-alt)] hover:text-[var(--text-primary)]'
                  }`}
                >
                  <span className={`shrink-0 ${active ? 'text-[var(--brand-primary)]' : 'opacity-80'}`}>
                    {item.icon}
                  </span>
                  <span className="truncate">{t(item.labelKey)}</span>
                </button>
              );
            })}
          </div>
        ))}
      </nav>

      <div className="p-2.5 border-t border-[var(--border-hairline)]">
        {user ? (
          <div className="flex items-center justify-between gap-2 px-2.5 py-2 rounded-2xl bg-[var(--bg-surface-alt)] border border-[var(--border-hairline)]">
            <div className="min-w-0">
              <div title={user.username} className="text-[13px] font-medium truncate">
                {user.username}
              </div>
              <div title={user.email} className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate">
                {user.email}
              </div>
            </div>
            <button
              type="button"
              onClick={() => {
                setMobileOpen(false);
                onLogout();
              }}
              className="p-1.5 rounded-full text-[var(--text-secondary)] hover:text-[var(--sem-red)] hover:bg-[var(--bg-surface)] transition-colors cursor-pointer shrink-0"
              title={t('signOut')}
              aria-label={t('signOut')}
            >
              <LogOut className="w-4 h-4" />
            </button>
          </div>
        ) : (
          <div className="flex flex-col gap-2">
            <button
              type="button"
              onClick={() => {
                onNavigate('login');
                setMobileOpen(false);
              }}
              className="g-btn-primary py-2 text-[13px] inline-flex items-center justify-center gap-1.5 cursor-pointer"
            >
              <LogIn className="w-4 h-4" />
              {t('signIn')}
            </button>
            <button
              type="button"
              onClick={() => {
                onNavigate('register');
                setMobileOpen(false);
              }}
              className="g-btn-outline py-1.5 text-[12px] inline-flex items-center justify-center gap-1.5 cursor-pointer"
            >
              <UserPlus className="w-3.5 h-3.5" />
              {t('signUp')}
            </button>
          </div>
        )}
      </div>
    </div>
  );

  return (
    <div className="min-h-screen flex bg-[var(--bg-canvas)] text-[var(--text-primary)] relative isolate">
      {/* Subtle Luminescent Ambient Top Glow */}
      <div
        aria-hidden="true"
        className="g-ambient-glow pointer-events-none fixed inset-x-0 top-0 h-56 z-0 print:hidden"
      />

      {/* Desktop Floating Island Sidebar (sticky is already positioned; no z-index so main's fixed modals overlay cleanly) */}
      <aside className="hidden lg:block print:hidden w-[204px] shrink-0 bg-[var(--bg-surface)] border border-[var(--border-hairline)] rounded-[20px] shadow-[var(--shadow-card)] sticky top-3 h-[calc(100vh-1.5rem)] ml-3 mr-1 my-3 overflow-hidden">
        {navContent}
      </aside>

      {/* Mobile Drawer */}
      {mobileOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="导航菜单"
          className="fixed inset-0 z-40 lg:hidden print:hidden bg-slate-950/45 backdrop-blur-[3px]"
          onMouseDown={(e) => {
            backdropMouseDownRef.current = e.target === e.currentTarget;
          }}
          onClick={(e) => {
            if (backdropMouseDownRef.current && e.target === e.currentTarget) {
              setMobileOpen(false);
            }
            backdropMouseDownRef.current = false;
          }}
        >
          <aside
            ref={mobileDrawerRef}
            tabIndex={-1}
            className="w-[220px] h-full bg-[var(--bg-surface)] border-r border-[var(--border-hairline)] shadow-[var(--shadow-popover)] outline-none"
            onClick={(e) => e.stopPropagation()}
          >
            {navContent}
          </aside>
        </div>
      )}

      {/* Main Content (relative without z-index so fixed z-50 modals participate in root stacking order) */}
      <div className="flex-1 min-w-0 flex flex-col relative">
        <header
          className="h-15 sticky top-0 z-30 print:hidden backdrop-blur-md border-b border-[var(--border-hairline)] px-4 lg:px-7 flex items-center justify-between gap-3"
          style={{ backgroundColor: 'var(--topbar-bg)' }}
        >
          <div className="flex items-center gap-2.5 sm:gap-3 min-w-0">
            <button
              type="button"
              onClick={() => setMobileOpen(true)}
              className="lg:hidden p-2 rounded-full bg-[var(--bg-surface)] border border-[var(--border-hairline)] hover:bg-[var(--bg-surface-alt)] transition-colors cursor-pointer shrink-0"
              aria-label="打开导航"
            >
              <Menu className="w-4 h-4" />
            </button>
            {activeBreadcrumb && (
              <nav aria-label="当前位置" className="hidden md:block min-w-0">
                <span className="block text-[13px] font-medium text-[var(--text-secondary)] truncate">
                  {activeBreadcrumb}
                </span>
              </nav>
            )}
          </div>

          <div className="flex items-center gap-2.5 shrink-0">
            <button
              type="button"
              onClick={openCommandPalette}
              className="hidden sm:inline-flex items-center gap-2 px-3.5 py-1.5 rounded-full bg-[var(--bg-surface)] text-[12px] text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:border-[var(--border-strong)] transition-colors cursor-pointer border border-[var(--border-hairline)] shadow-[var(--shadow-card)]"
            >
              <Search className="w-3.5 h-3.5 text-[var(--brand-primary)]" />
              <span>{t('searchPlaceholder')}</span>
            </button>
            <button
              type="button"
              onClick={openCommandPalette}
              aria-label="打开快速跳转面板"
              className="sm:hidden p-2 rounded-full bg-[var(--bg-surface)] border border-[var(--border-hairline)] hover:bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] transition-colors cursor-pointer"
            >
              <Search className="w-4 h-4" />
            </button>
            <button
              type="button"
              onClick={onToggleDark}
              className="p-2 rounded-full bg-[var(--bg-surface)] border border-[var(--border-hairline)] hover:bg-[var(--bg-surface-alt)] hover:border-[var(--border-strong)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] transition-colors cursor-pointer shadow-[var(--shadow-card)]"
              title={dark ? '切换浅色模式' : '切换深色模式'}
              aria-label="切换主题"
            >
              {dark ? <Sun className="w-4 h-4" /> : <Moon className="w-4 h-4" />}
            </button>
          </div>
        </header>

        <main className="flex-1 p-4 lg:p-7 max-w-[1400px] w-full mx-auto">
          {user?.must_change_password && route !== 'me-profile' && (
            <div
              role="alert"
              className="mb-5 rounded-xl border border-[var(--sem-amber)] bg-[var(--sem-amber-bg)] px-4 py-3 text-[13px] text-[var(--sem-amber)] flex flex-wrap items-center justify-between gap-3"
            >
              <span className="inline-flex items-center gap-2 font-medium">
                <AlertTriangle className="w-4 h-4 shrink-0" />
                当前账号正在使用系统初始化默认密码，存在安全风险，请尽快修改为强密码。
              </span>
              <button
                type="button"
                onClick={() => onNavigate('me-profile')}
                className="g-btn-tonal px-3 py-1 text-[12px] cursor-pointer shrink-0"
              >
                立即前往修改
              </button>
            </div>
          )}
          {children}
        </main>
      </div>

      <CommandPalette items={commandItems} onSelect={onNavigate} />
    </div>
  );
}
