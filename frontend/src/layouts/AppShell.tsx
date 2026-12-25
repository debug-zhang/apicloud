import { useEffect, useState, type ReactNode } from 'react';
import {
  Activity,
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
import { modalStack } from '../components/ModalDialog';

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

  useEffect(() => {
    if (!mobileOpen) return;
    const token = Symbol('mobile-drawer');
    modalStack.push(token);
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && modalStack[modalStack.length - 1] === token) {
        e.preventDefault();
        e.stopPropagation();
        setMobileOpen(false);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
    };
  }, [mobileOpen]);

  const isAdmin = user?.role === 'admin';
  const isTeamLead = Boolean(user?.team && user.team.join_status === 'active' && user.team.team_role === 'tl');

  const sections: Array<{ titleKey: I18nKey; badge?: string; items: NavItem[] }> = [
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
      badge: '只读',
      items: [
        { id: 'team-overview', labelKey: 'navTeamOverview', sectionKey: 'navTeam', icon: <LayoutDashboard className="w-4 h-4" /> },
        { id: 'team-members', labelKey: 'navTeamMembers', sectionKey: 'navTeam', icon: <Users className="w-4 h-4" /> },
        { id: 'team-keys', labelKey: 'navTeamKeys', sectionKey: 'navTeam', icon: <KeyRound className="w-4 h-4" /> },
        { id: 'team-logs', labelKey: 'navTeamLogs', sectionKey: 'navTeam', icon: <ScrollText className="w-4 h-4" /> },
        { id: 'team-pools', labelKey: 'navTeamPools', sectionKey: 'navTeam', icon: <Server className="w-4 h-4" /> },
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

  const navContent = (
    <div className="flex flex-col h-full">
      <div className="h-14 px-4 flex items-center justify-between border-b border-[var(--border-hairline)]">
        <button
          type="button"
          onClick={() => {
            onNavigate('status');
            setMobileOpen(false);
          }}
          className="flex items-center gap-2.5 cursor-pointer"
        >
          <img src="/favicon.svg" alt="APICloud" className="w-8 h-8 rounded-xl shrink-0" />
          <div className="text-left leading-tight">
            <div className="font-semibold text-[15px] tracking-tight text-[var(--text-primary)]">
              {t('appTitle')}
            </div>
            <div className="text-[10px] text-[var(--text-tertiary)]">OpenAI Gateway</div>
          </div>
        </button>
        <button
          type="button"
          aria-label="关闭导航"
          onClick={() => setMobileOpen(false)}
          className="lg:hidden p-1.5 rounded-lg hover:bg-[var(--bg-surface-alt)]"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <nav className="flex-1 overflow-y-auto px-3 py-4 flex flex-col gap-5">
        {sections.map((sec) => (
          <div key={sec.titleKey} className="flex flex-col gap-1">
            <div className="px-3 pb-1 flex items-center justify-between text-[11px] font-semibold uppercase tracking-wider text-[var(--text-tertiary)]">
              <span>{t(sec.titleKey)}</span>
              {sec.badge && (
                <span className="text-[10px] px-1.5 py-0.2 rounded bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]">
                  {sec.badge}
                </span>
              )}
            </div>
            {sec.items.map((item) => {
              const active = route === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onMouseEnter={() => onPrefetch?.(item.id)}
                  onFocus={() => onPrefetch?.(item.id)}
                  onClick={() => {
                    onNavigate(item.id);
                    setMobileOpen(false);
                  }}
                  className={`w-full px-3 py-2 rounded-full flex items-center gap-2.5 text-[13px] font-medium transition-colors cursor-pointer ${
                    active
                      ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                      : 'text-[var(--text-secondary)] hover:bg-[var(--bg-surface-alt)] hover:text-[var(--text-primary)]'
                  }`}
                >
                  {item.icon}
                  <span className="truncate">{t(item.labelKey)}</span>
                </button>
              );
            })}
          </div>
        ))}
      </nav>

      <div className="p-3 border-t border-[var(--border-hairline)]">
        {user ? (
          <div className="flex items-center justify-between gap-2 px-2 py-1.5 rounded-xl bg-[var(--bg-surface-alt)]">
            <div className="min-w-0">
              <div className="text-[12px] font-medium truncate">{user.username}</div>
              <div className="text-[10px] font-mono-num text-[var(--text-tertiary)] truncate">
                {user.email}
              </div>
            </div>
            <button
              type="button"
              onClick={() => {
                setMobileOpen(false);
                onLogout();
              }}
              className="p-1.5 rounded-lg text-[var(--text-secondary)] hover:text-[var(--sem-red)] cursor-pointer shrink-0"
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
    <div className="min-h-screen flex bg-[var(--bg-canvas)] text-[var(--text-primary)]">
      {/* Desktop Sidebar */}
      <aside className="hidden lg:block w-64 shrink-0 bg-[var(--bg-surface)] border-r border-[var(--border-hairline)] sticky top-0 h-screen">
        {navContent}
      </aside>

      {/* Mobile Drawer */}
      {mobileOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="导航菜单"
          className="fixed inset-0 z-40 lg:hidden bg-black/45"
          onClick={() => setMobileOpen(false)}
        >
          <aside
            className="w-64 h-full bg-[var(--bg-surface)] border-r border-[var(--border-hairline)]"
            onClick={(e) => e.stopPropagation()}
          >
            {navContent}
          </aside>
        </div>
      )}

      {/* Main Content */}
      <div className="flex-1 min-w-0 flex flex-col">
        <header className="h-14 sticky top-0 z-30 bg-[var(--bg-surface)]/90 backdrop-blur border-b border-[var(--border-hairline)] px-4 lg:px-6 flex items-center justify-between gap-3">
          <div className="flex items-center gap-3">
            <button
              type="button"
              onClick={() => setMobileOpen(true)}
              className="lg:hidden p-1.5 rounded-lg hover:bg-[var(--bg-surface-alt)]"
              aria-label="打开导航"
            >
              <Menu className="w-5 h-5" />
            </button>
            <button
              type="button"
              onClick={() =>
                window.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', metaKey: true }))
              }
              className="hidden sm:inline-flex items-center gap-2 px-3 py-1.5 rounded-full bg-[var(--bg-surface-alt)] text-[12px] text-[var(--text-secondary)] hover:text-[var(--text-primary)] cursor-pointer border border-[var(--border-hairline)]"
            >
              <Search className="w-3.5 h-3.5" />
              <span>{t('searchPlaceholder')}</span>
            </button>
          </div>

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onToggleDark}
              className="p-2 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] cursor-pointer"
              title={dark ? '切换浅色模式' : '切换 Google 深色模式'}
              aria-label="切换主题"
            >
              {dark ? <Sun className="w-4 h-4" /> : <Moon className="w-4 h-4" />}
            </button>
          </div>
        </header>

        <main className="flex-1 p-4 lg:p-7 max-w-[1400px] w-full mx-auto">{children}</main>
      </div>

      <CommandPalette items={commandItems} onSelect={onNavigate} />
    </div>
  );
}
