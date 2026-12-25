import { createContext, useContext } from 'react';

export type Locale = 'zh-CN' | 'en-US';
const LOCALE_STORAGE_KEY = 'apicloud_locale_v1';

const dict = {
  'zh-CN': {
    appTitle: 'APICloud',
    appSubtitle: '团队内部 OpenAI 协作网关',
    navPublic: '公共视图',
    navStatus: '通道状态监控',
    navMember: '工作台',
    navOverview: '个人概览',
    navApiKeys: '我的 API Key',
    navUsageErrors: '调用明细与错误诊断',
    navProfile: '个人设置',
    navTeam: '团队视图（只读）',
    navTeamOverview: '团队总览',
    navTeamMembers: '团队成员',
    navTeamKeys: '团队 Key',
    navTeamLogs: '团队调用与错误',
    navTeamPools: '号池健康',
    navAdmin: '管理员控制台',
    navAdminOverview: '全局概览',
    navAdminTeams: '团队与 TL 管理',
    navAdminUsers: '用户与额度',
    navAdminKeys: '全局 API Key',
    navAdminAccounts: 'OpenAI 账号池',
    navAdminGroups: '分组策略',
    navAdminProxies: '代理与出口 IP',
    navAdminSettings: '系统设置与调度',
    navAdminLogs: '全局日志与审计',
    signIn: '登录',
    signUp: '邮箱注册',
    signOut: '退出登录',
    readOnlyBadge: '仅查看 · 只读权限',
    unlimited: '不限额',
    blocked: '已封禁/0额度',
    searchPlaceholder: '快速跳转… (⌘K)',
    refresh: '刷新',
    create: '新建',
    save: '保存',
    cancel: '取消',
    close: '关闭',
    copy: '复制',
    copied: '已复制',
    loading: '正在加载…',
    noData: '暂无数据',
    statusNormal: '正常',
    statusQuotaPaused: '配额暂停',
    statusTempUnschedulable: '临时冷却',
    statusRateLimited: '限流中',
    statusOverloaded: '过载冷却',
    statusError: '异常',
    statusDisabled: '已停用',
    statusSchedulableOff: '暂停调度',
  },
  'en-US': {
    appTitle: 'APICloud',
    appSubtitle: 'Internal Team OpenAI Gateway',
    navPublic: 'Public',
    navStatus: 'Channel Status Monitor',
    navMember: 'Workspace',
    navOverview: 'Overview',
    navApiKeys: 'My API Keys',
    navUsageErrors: 'Usage & Error Diagnostics',
    navProfile: 'Profile',
    navTeam: 'Team View (Read-Only)',
    navTeamOverview: 'Team Overview',
    navTeamMembers: 'Team Members',
    navTeamKeys: 'Team Keys',
    navTeamLogs: 'Team Usage & Errors',
    navTeamPools: 'Pool Health',
    navAdmin: 'Admin Console',
    navAdminOverview: 'Global Overview',
    navAdminTeams: 'Teams & Leads',
    navAdminUsers: 'Users & Quotas',
    navAdminKeys: 'Global API Keys',
    navAdminAccounts: 'OpenAI Accounts',
    navAdminGroups: 'Groups',
    navAdminProxies: 'Proxies & Exit IPs',
    navAdminSettings: 'Settings & Scheduling',
    navAdminLogs: 'Logs & Audit Trail',
    signIn: 'Sign in',
    signUp: 'Sign up',
    signOut: 'Sign out',
    readOnlyBadge: 'Read-only access',
    unlimited: 'Unlimited',
    blocked: 'Blocked ($0)',
    searchPlaceholder: 'Quick jump… (⌘K)',
    refresh: 'Refresh',
    create: 'Create',
    save: 'Save',
    cancel: 'Cancel',
    close: 'Close',
    copy: 'Copy',
    copied: 'Copied',
    loading: 'Loading…',
    noData: 'No data yet',
    statusNormal: 'Active',
    statusQuotaPaused: 'Quota Paused',
    statusTempUnschedulable: 'Cooling',
    statusRateLimited: 'Rate Limited',
    statusOverloaded: 'Overloaded',
    statusError: 'Error',
    statusDisabled: 'Disabled',
    statusSchedulableOff: 'Unschedulable',
  },
} as const;

export type I18nKey = keyof (typeof dict)['zh-CN'];

export function loadStoredLocale(): Locale {
  try {
    const raw = localStorage.getItem(LOCALE_STORAGE_KEY);
    if (raw === 'en-US' || raw === 'zh-CN') return raw;
  } catch {
    // ignore
  }
  return 'zh-CN';
}

export function persistLocale(locale: Locale): void {
  try {
    localStorage.setItem(LOCALE_STORAGE_KEY, locale);
  } catch {
    // ignore
  }
}

export interface I18nContextValue {
  locale: Locale;
  setLocale: (l: Locale) => void;
  t: (k: I18nKey) => string;
}

export const I18nContext = createContext<I18nContextValue>({
  locale: 'zh-CN',
  setLocale: () => {},
  t: (k) => dict['zh-CN'][k],
});

export function translate(locale: Locale, key: I18nKey): string {
  return dict[locale][key] ?? dict['zh-CN'][key];
}

export function useI18n(): I18nContextValue {
  return useContext(I18nContext);
}
