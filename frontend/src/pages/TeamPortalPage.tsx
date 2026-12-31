import { type KeyboardEvent, useEffect, useMemo, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import {
  Activity,
  AlertCircle,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Copy,
  Cpu,
  DollarSign,
  Eye,
  RefreshCw,
  RotateCcw,
  Search,
  Users,
  X,
} from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { EmptyState } from '../components/EmptyState';
import { ErrorDiagnosticModal } from '../components/ErrorDiagnosticModal';
import { KpiCard } from '../components/KpiCard';
import { QuotaBar } from '../components/QuotaBar';
import { RelativeTime } from '../components/RelativeTime';
import { useToast } from '../components/ToastProvider';
import type {
  ErrorLogItem,
  TeamMemberItem,
  TeamOverviewResponse,
  UsageLogItem,
} from '../types';
import {
  DIAGNOSTIC_CATEGORY_OPTIONS,
  DIAGNOSTIC_STATUS_OPTIONS,
  diagnosticToneBadgeClass,
  getErrorCategoryMeta,
  getErrorPhaseMeta,
  hasActiveTextSelection,
  resolveErrorCategoryCode,
  summarizeUserAgent,
} from '../utils/errorDiagnostics';
import {
  copyToClipboard,
  formatCompactNumber,
  formatDurationMs,
  formatUsd,
  parseLimit,
  quotaRawRatio,
  toNum,
} from '../utils/format';

export type TeamViewTab = 'overview' | 'members' | 'logs';
type LogSubTab = 'usage' | 'errors';
type MemberStatusFilter = 'all' | 'active' | 'pending' | 'disabled';

function readLogSubTabFromLocation(): LogSubTab {
  if (typeof window === 'undefined') return 'usage';
  const params = new URLSearchParams(window.location.search);
  return params.get('tab') === 'errors' ? 'errors' : 'usage';
}

const ERR_PAGE_SIZE = 30;
const USAGE_PAGE_SIZE = 30;

const TAB_META: Record<TeamViewTab, { title: string; subtitle: string }> = {
  overview: {
    title: '团队总览',
    subtitle: '查看本团队成员活跃度、额度消耗排行与 24 小时调用概览',
  },
  members: {
    title: '团队成员',
    subtitle: '查看本团队成员状态、并发配置与 1d / 7d 额度使用情况',
  },
  logs: {
    title: '团队调用与错误',
    subtitle: '按成员、模型与端点追踪本团队调用明细与错误诊断',
  },
};

function memberInitial(username: string | null | undefined, email: string | null | undefined): string {
  const src = (username || email || '?').trim();
  return src ? src.slice(0, 1).toUpperCase() : '?';
}

export function TeamPortalPage({
  teamId,
  teamName,
  tab,
}: {
  teamId: number;
  teamName?: string;
  tab: TeamViewTab;
}) {
  const hasToken = Boolean(getStoredToken());

  const {
    data: overview,
    isLoading: overviewLoading,
    isFetching: overviewFetching,
    isError: overviewError,
    error: overviewErrObj,
    refetch: refetchOverview,
  } = useQuery<TeamOverviewResponse>({
    queryKey: ['team-overview', teamId],
    queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/overview`, { signal }),
    enabled: hasToken && tab === 'overview',
  });

  const {
    data: membersRes,
    isLoading: membersLoading,
    isFetching: membersFetching,
    isError: membersError,
    error: membersErrObj,
    refetch: refetchMembers,
  } = useQuery<{ members: TeamMemberItem[] }>({
    queryKey: ['team-members', teamId],
    queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/members`, { signal }),
    enabled: hasToken && (tab === 'members' || tab === 'overview' || tab === 'logs'),
    staleTime: 30_000,
  });

  // Member search & status filter
  const [memberSearch, setMemberSearch] = useState('');
  const [memberStatusFilter, setMemberStatusFilter] = useState<MemberStatusFilter>('all');

  // Logs sub-tab, filter & pagination state
  const [logSubTab, setLogSubTab] = useState<LogSubTab>(() => readLogSubTabFromLocation());
  const usageTabRef = useRef<HTMLButtonElement>(null);
  const errorsTabRef = useRef<HTMLButtonElement>(null);
  const [logUserId, setLogUserId] = useState('');
  const [logModel, setLogModel] = useState('');
  const [logEndpoint, setLogEndpoint] = useState('');
  const [logStream, setLogStream] = useState<'all' | 'true' | 'false'>('all');
  const [logRange, setLogRange] = useState<'all' | '24h' | '7d' | '30d'>('7d');
  const [logPage, setLogPage] = useState(1);
  const [errPage, setErrPage] = useState(1);
  const [errStatusCode, setErrStatusCode] = useState('');
  const [errCategory, setErrCategory] = useState('');
  const [errRequestId, setErrRequestId] = useState('');
  const [debouncedErrRequestId, setDebouncedErrRequestId] = useState('');
  const [selectedErr, setSelectedErr] = useState<ErrorLogItem | null>(null);
  const [cachedLogModels, setCachedLogModels] = useState<string[]>([]);
  const [cachedLogEndpoints, setCachedLogEndpoints] = useState<string[]>([]);
  const toast = useToast();

  useEffect(() => {
    const trimmed = errRequestId.trim();
    if (trimmed === debouncedErrRequestId) return;
    const timer = setTimeout(() => {
      setDebouncedErrRequestId(trimmed);
      setErrPage(1);
    }, 300);
    return () => clearTimeout(timer);
  }, [errRequestId, debouncedErrRequestId]);

  useEffect(() => {
    setMemberSearch('');
    setMemberStatusFilter('all');
    setLogSubTab(readLogSubTabFromLocation());
    setCachedLogModels([]);
    setCachedLogEndpoints([]);
    setLogUserId('');
    setLogModel('');
    setLogEndpoint('');
    setLogStream('all');
    setLogRange('7d');
    setLogPage(1);
    setErrPage(1);
    setErrStatusCode('');
    setErrCategory('');
    setErrRequestId('');
    setDebouncedErrRequestId('');
    setSelectedErr(null);
  }, [teamId]);

  // Read `?tab=errors` from URL when entering /team/logs or navigating browser history
  useEffect(() => {
    if (tab !== 'logs') {
      setSelectedErr(null);
      return;
    }
    if (typeof window === 'undefined') return;
    const syncFromLocation = () => setLogSubTab(readLogSubTabFromLocation());
    syncFromLocation();
    window.addEventListener('popstate', syncFromLocation);
    return () => window.removeEventListener('popstate', syncFromLocation);
  }, [tab]);

  const selectLogSubTab = (next: LogSubTab) => {
    setLogSubTab(next);
    if (tab !== 'logs' || typeof window === 'undefined') return;
    const p = new URLSearchParams(window.location.search);
    if (next === 'errors') {
      p.set('tab', 'errors');
    } else {
      p.delete('tab');
    }
    const qs = p.toString();
    const nextUrl = `${window.location.pathname}${qs ? `?${qs}` : ''}`;
    if (nextUrl !== `${window.location.pathname}${window.location.search}`) {
      window.history.replaceState(null, '', nextUrl);
    }
  };

  const handleLogSubTabKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    let next: LogSubTab | null = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
      next = logSubTab === 'usage' ? 'errors' : 'usage';
    } else if (e.key === 'Home') {
      next = 'usage';
    } else if (e.key === 'End') {
      next = 'errors';
    }
    if (!next) return;
    e.preventDefault();
    selectLogSubTab(next);
    if (next === 'usage') {
      usageTabRef.current?.focus();
    } else {
      errorsTabRef.current?.focus();
    }
  };

  const buildTeamUsageParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(logPage));
    p.set('page_size', String(USAGE_PAGE_SIZE));
    p.set('range', logRange);
    if (logUserId) p.set('user_id', logUserId);
    if (logModel) p.set('model', logModel);
    if (logEndpoint) p.set('endpoint', logEndpoint);
    if (logStream !== 'all') p.set('stream', logStream);
    return p.toString();
  };

  const buildTeamErrorParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(errPage));
    p.set('page_size', String(ERR_PAGE_SIZE));
    p.set('range', logRange);
    if (logUserId) p.set('user_id', logUserId);
    if (logModel) p.set('model', logModel);
    if (logEndpoint) p.set('endpoint', logEndpoint);
    if (errStatusCode) p.set('status_code', errStatusCode);
    if (errCategory) p.set('error_category', errCategory);
    if (debouncedErrRequestId) p.set('request_id', debouncedErrRequestId);
    return p.toString();
  };

  const {
    data: usageRes,
    isLoading: usageLoading,
    isFetching: usageFetching,
    isPlaceholderData: usagePlaceholder,
    isError: usageError,
    error: usageErrObj,
    refetch: refetchTeamUsage,
  } = useQuery<{
    items: UsageLogItem[];
    total?: number;
    filter_options?: { models?: string[]; endpoints?: string[] };
  }>({
    queryKey: ['team-usage', teamId, logPage, logRange, logUserId, logModel, logEndpoint, logStream],
    queryFn: ({ signal }) =>
      apiFetch(`/api/v1/team/${teamId}/usage?${buildTeamUsageParams()}`, { signal }),
    enabled: hasToken && tab === 'logs',
    placeholderData: (prev, prevQuery) =>
      prevQuery?.queryKey[1] === teamId ? prev : undefined,
  });

  useEffect(() => {
    if (usageRes?.filter_options?.models) setCachedLogModels(usageRes.filter_options.models);
    if (usageRes?.filter_options?.endpoints) setCachedLogEndpoints(usageRes.filter_options.endpoints);
  }, [usageRes?.filter_options]);

  const members = useMemo(() => membersRes?.members ?? [], [membersRes?.members]);
  const rawTeamModelOptions = usageRes?.filter_options?.models ?? cachedLogModels;
  const rawTeamEndpointOptions = usageRes?.filter_options?.endpoints ?? cachedLogEndpoints;
  const teamModelOptions =
    logModel && !rawTeamModelOptions.includes(logModel)
      ? [logModel, ...rawTeamModelOptions]
      : rawTeamModelOptions;
  const teamEndpointOptions =
    logEndpoint && !rawTeamEndpointOptions.includes(logEndpoint)
      ? [logEndpoint, ...rawTeamEndpointOptions]
      : rawTeamEndpointOptions;
  const hasGhostUser = Boolean(logUserId) && !members.some((m) => String(m.user_id) === logUserId);

  const {
    data: errRes,
    isLoading: errLoading,
    isFetching: errFetching,
    isPlaceholderData: errPlaceholder,
    isError: errError,
    error: errErrObj,
    refetch: refetchTeamErrors,
  } = useQuery<{
    items: ErrorLogItem[];
    total?: number;
  }>({
    queryKey: [
      'team-errors',
      teamId,
      errPage,
      logRange,
      logUserId,
      logModel,
      logEndpoint,
      errStatusCode,
      errCategory,
      debouncedErrRequestId,
    ],
    queryFn: ({ signal }) =>
      apiFetch(`/api/v1/team/${teamId}/errors?${buildTeamErrorParams()}`, { signal }),
    enabled: hasToken && tab === 'logs',
    placeholderData: (prev, prevQuery) =>
      prevQuery?.queryKey[1] === teamId ? prev : undefined,
  });

  const hasHiddenTeamErrFilter = Boolean(errStatusCode || errCategory || debouncedErrRequestId);

  const hasUsageData = usageRes !== undefined;
  const hasErrData = errRes !== undefined;
  const teamLogTotal = usageRes?.total ?? (usageRes?.items?.length ?? 0);
  const teamLogPages = Math.max(1, Math.ceil(teamLogTotal / USAGE_PAGE_SIZE));
  const teamErrTotal = errRes?.total ?? (errRes?.items?.length ?? 0);
  const teamErrPages = Math.max(1, Math.ceil(teamErrTotal / ERR_PAGE_SIZE));
  const usageBadgeIsError = usageError && !hasUsageData;
  const usageBadgeLabel = hasUsageData
    ? formatCompactNumber(teamLogTotal)
    : usageError
      ? '!'
      : '—';
  const errBadgeIsError = errError && !hasErrData;
  const errBadgeHasCount = hasErrData && teamErrTotal > 0;
  const errBadgeIsAlert = errBadgeHasCount || errBadgeIsError;
  const errBadgeLabel = hasErrData
    ? formatCompactNumber(teamErrTotal)
    : errError
      ? '!'
      : '—';

  useEffect(() => {
    if (!usagePlaceholder && usageRes && logPage > teamLogPages) {
      setLogPage(teamLogPages);
    }
  }, [logPage, teamLogPages, usagePlaceholder, usageRes]);

  useEffect(() => {
    if (!errPlaceholder && errRes && errPage > teamErrPages) {
      setErrPage(teamErrPages);
    }
  }, [errPage, errPlaceholder, errRes, teamErrPages]);

  const memberSummary = useMemo(() => {
    let activeCount = 0;
    let pendingCount = 0;
    let disabledCount = 0;
    let totalUsage1d = 0;
    let totalUsage7d = 0;
    const highUsageMembers: Array<{ member: TeamMemberItem; ratio7d: number }> = [];

    for (const m of members) {
      if (m.status === 'disabled') {
        disabledCount += 1;
        continue;
      }
      if (m.join_status === 'pending') {
        pendingCount += 1;
        continue;
      }
      if (m.join_status === 'active') {
        activeCount += 1;
        totalUsage1d += toNum(m.usage_1d);
        totalUsage7d += toNum(m.usage_7d);
        const lim7d = parseLimit(m.quota_limit_7d);
        if (lim7d !== null && lim7d > 0) {
          const ratio = quotaRawRatio(m.usage_7d, lim7d);
          if (ratio >= 0.8) {
            highUsageMembers.push({ member: m, ratio7d: ratio });
          }
        }
      }
    }

    highUsageMembers.sort((a, b) => b.ratio7d - a.ratio7d);

    return {
      activeCount,
      pendingCount,
      disabledCount,
      totalUsage1d,
      totalUsage7d,
      highUsageMembers: highUsageMembers.slice(0, 5),
    };
  }, [members]);

  const activeRankedMembers = useMemo(
    () =>
      members
        .filter((m) => m.status !== 'disabled' && m.join_status === 'active')
        .sort((a, b) => toNum(b.usage_7d) - toNum(a.usage_7d))
        .slice(0, 8),
    [members],
  );

  const filteredMembers = useMemo(() => {
    const q = memberSearch.trim().toLowerCase();
    return members.filter((m) => {
      if (memberStatusFilter === 'disabled' && m.status !== 'disabled') return false;
      if (memberStatusFilter === 'pending' && (m.status === 'disabled' || m.join_status !== 'pending')) {
        return false;
      }
      if (memberStatusFilter === 'active' && (m.status === 'disabled' || m.join_status !== 'active')) {
        return false;
      }
      if (!q) return true;
      return `${m.username ?? ''} ${m.email ?? ''}`.toLowerCase().includes(q);
    });
  }, [members, memberSearch, memberStatusFilter]);

  const handleRefreshCurrentTab = () => {
    if (tab === 'overview') {
      void refetchOverview();
      void refetchMembers();
    } else if (tab === 'members') {
      void refetchMembers();
    } else if (tab === 'logs') {
      void refetchTeamUsage();
      void refetchTeamErrors();
    }
  };

  const isTabFetching =
    (tab === 'overview' && (overviewFetching || membersFetching)) ||
    (tab === 'members' && membersFetching) ||
    (tab === 'logs' && (usageFetching || errFetching));

  const displayTeamName = overview?.team?.name || teamName;
  const req24h = overview?.last_24h?.requests ?? 0;
  const err24h = overview?.last_24h?.errors ?? 0;
  const successRate24h =
    req24h + err24h > 0 ? `${((req24h / (req24h + err24h)) * 100).toFixed(1)}%` : '—';

  return (
    <div className="flex flex-col gap-5" data-testid="team-portal-view">
      {/* Header */}
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2.5">
            <h1 className="text-[24px] font-semibold tracking-tight">{TAB_META[tab].title}</h1>
            {displayTeamName && (
              <span className="inline-flex items-center px-2.5 py-0.5 rounded-full text-[12px] font-medium bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]">
                {displayTeamName}
              </span>
            )}
          </div>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5 text-pretty">
            {TAB_META[tab].subtitle}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2.5 max-w-full sm:shrink-0">
          {tab === 'logs' && (
            <div
              role="tablist"
              aria-label="团队日志视图切换"
              className="inline-flex items-center rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)] max-w-full overflow-x-auto"
            >
              <button
                ref={usageTabRef}
                type="button"
                role="tab"
                id="team-logs-tab-usage"
                tabIndex={logSubTab === 'usage' ? 0 : -1}
                aria-selected={logSubTab === 'usage'}
                aria-controls={logSubTab === 'usage' ? 'team-logs-panel-usage' : undefined}
                onClick={() => selectLogSubTab('usage')}
                onKeyDown={handleLogSubTabKeyDown}
                className={`px-3 sm:px-3.5 py-1.5 rounded-full text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 transition-colors cursor-pointer ${
                  logSubTab === 'usage'
                    ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                    : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                <span>团队调用明细</span>
                <span
                  title={usageBadgeIsError ? '团队调用记录加载失败，点击查看详情' : undefined}
                  className={`px-1.5 py-0.5 rounded-full text-[11px] font-mono-num ${
                    usageBadgeIsError
                      ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-semibold'
                      : logSubTab === 'usage'
                        ? 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                        : 'bg-[var(--bg-surface)]/80 text-[var(--text-secondary)]'
                  }`}
                >
                  {usageBadgeLabel}
                </span>
              </button>
              <button
                ref={errorsTabRef}
                type="button"
                role="tab"
                id="team-logs-tab-errors"
                tabIndex={logSubTab === 'errors' ? 0 : -1}
                aria-selected={logSubTab === 'errors'}
                aria-controls={logSubTab === 'errors' ? 'team-logs-panel-errors' : undefined}
                onClick={() => selectLogSubTab('errors')}
                onKeyDown={handleLogSubTabKeyDown}
                className={`px-3 sm:px-3.5 py-1.5 rounded-full text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 transition-colors cursor-pointer ${
                  logSubTab === 'errors'
                    ? 'bg-[var(--bg-surface)] text-[var(--sem-red)] shadow-xs'
                    : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                <span>团队错误诊断</span>
                <span
                  title={errBadgeIsError ? '团队错误记录加载失败，点击查看详情' : undefined}
                  className={`px-1.5 py-0.5 rounded-full text-[11px] font-mono-num inline-flex items-center gap-1 ${
                    errBadgeIsAlert
                      ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-semibold'
                      : logSubTab === 'errors'
                        ? 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                        : 'bg-[var(--bg-surface)]/80 text-[var(--text-secondary)]'
                  }`}
                >
                  {errBadgeHasCount && (
                    <span className="w-1.5 h-1.5 rounded-full bg-[var(--sem-red)]" aria-hidden />
                  )}
                  {errBadgeLabel}
                </span>
              </button>
            </div>
          )}
          <button
            type="button"
            onClick={handleRefreshCurrentTab}
            className="g-btn-outline px-3.5 py-1.5 text-[12px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${isTabFetching ? 'animate-spin' : ''}`} />
            刷新
          </button>
        </div>
      </div>

      {/* Overview Tab */}
      {tab === 'overview' && overviewError && !overview && (
        <div className="g-card p-8 flex flex-col items-center text-center gap-3">
          <div className="text-[15px] font-semibold text-[var(--text-primary)]">加载团队总览失败</div>
          <div className="text-[13px] text-[var(--text-secondary)]">
            {overviewErrObj instanceof Error ? overviewErrObj.message : '服务暂时不可达，请重试'}
          </div>
          <button
            type="button"
            onClick={() => void refetchOverview()}
            className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
          >
            重试
          </button>
        </div>
      )}

      {tab === 'overview' && overviewLoading && !overview && (
        <div className="flex flex-col gap-5" aria-busy="true" aria-label="加载团队总览中">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
            {[0, 1, 2, 3].map((idx) => (
              <div key={idx} className="g-card p-5 h-28 g-skeleton" />
            ))}
          </div>
          <div className="grid grid-cols-1 lg:grid-cols-12 gap-4">
            <div className="g-card p-5 h-64 lg:col-span-7 g-skeleton" />
            <div className="g-card p-5 h-64 lg:col-span-5 g-skeleton" />
          </div>
        </div>
      )}

      {tab === 'overview' && overview && (
        <div className="flex flex-col gap-5">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
            <KpiCard
              label="团队活跃成员"
              value={String(overview.member_count ?? 0)}
              subtext={overview.team?.name ?? '—'}
              icon={<Users className="w-4 h-4" />}
              accent="blue"
            />
            <KpiCard
              label="24h 团队请求"
              value={formatCompactNumber(req24h)}
              subtext={`成功率 ${successRate24h} · 错误 ${formatCompactNumber(err24h)}`}
              icon={<Activity className="w-4 h-4" />}
              accent="green"
            />
            <KpiCard
              label="24h 总 Tokens"
              value={formatCompactNumber(overview.last_24h?.total_tokens ?? 0)}
              subtext={`真实 ${formatCompactNumber(overview.last_24h?.real_tokens ?? 0)}`}
              icon={<Cpu className="w-4 h-4" />}
              accent="amber"
            />
            <KpiCard
              label="24h 实扣额度"
              value={formatUsd(overview.last_24h?.actual_cost ?? '0')}
              subtext="含倍率折算实扣"
              icon={<DollarSign className="w-4 h-4" />}
              accent="gray"
            />
          </div>

          <div className="grid grid-cols-1 lg:grid-cols-12 gap-4">
            {/* Left 7 cols: Active member 7d usage leaderboard */}
            <div className="g-card p-5 lg:col-span-7 flex flex-col gap-3">
              <div className="flex items-center justify-between gap-2">
                <div>
                  <div className="text-[14px] font-semibold">活跃成员 7d 额度消耗排行</div>
                  <div className="text-[11px] text-[var(--text-tertiary)] mt-0.5">
                    按自然周消耗从高到低排列，展示前 {activeRankedMembers.length} 位活跃成员
                  </div>
                </div>
                <span className="px-2.5 py-0.5 rounded-full text-[11px] font-mono-num bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                  共 {memberSummary.activeCount} 位活跃
                </span>
              </div>
              {membersError ? (
                <div className="text-[12px] text-[var(--sem-red)] py-6 text-center">
                  加载成员失败：{membersErrObj instanceof Error ? membersErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchMembers()} className="underline ml-1 cursor-pointer">
                    重试
                  </button>
                </div>
              ) : membersLoading && !membersRes ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">正在加载成员排行…</div>
              ) : activeRankedMembers.length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">暂无活跃成员数据</div>
              ) : (
                <div className="flex flex-col divide-y divide-[var(--border-hairline)]">
                  {activeRankedMembers.map((m, idx) => (
                    <div
                      key={m.user_id}
                      className="flex flex-col sm:flex-row sm:items-center justify-between gap-2.5 sm:gap-4 py-2.5"
                    >
                      <div className="flex items-center gap-3 min-w-0 flex-1">
                        <span
                          className={`w-6 h-6 rounded-full text-[11px] font-mono-num font-semibold inline-flex items-center justify-center shrink-0 ${
                            idx < 3
                              ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                              : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                          }`}
                        >
                          {idx + 1}
                        </span>
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-1.5">
                            <span title={m.username} className="text-[13px] font-medium truncate">
                              {m.username || '—'}
                            </span>
                            {m.team_role === 'tl' && (
                              <span className="px-1.5 py-0.5 rounded text-[10px] font-medium bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)] shrink-0">
                                TL
                              </span>
                            )}
                          </div>
                          <div title={m.email} className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate">
                            {m.email || '—'}
                          </div>
                        </div>
                      </div>
                      <div className="w-full sm:w-64 shrink-0 flex flex-col gap-0.5">
                        <QuotaBar
                          compact
                          label="7d"
                          used={toNum(m.usage_7d)}
                          limit={parseLimit(m.quota_limit_7d)}
                        />
                        <div className="text-[10px] font-mono-num text-[var(--text-tertiary)] text-right">
                          今日 {formatUsd(m.usage_1d)}
                        </div>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {/* Right 5 cols: Team composition & quota alerts */}
            <div className="g-card p-5 lg:col-span-5 flex flex-col gap-4">
              <div>
                <div className="text-[14px] font-semibold">团队构成与额度水位</div>
                <div className="text-[11px] text-[var(--text-tertiary)] mt-0.5">
                  成员状态分布与 7d 高水位消耗预警（≥80%）
                </div>
              </div>

              {membersError ? (
                <div className="text-[12px] text-[var(--sem-red)] py-6 text-center">
                  加载团队构成失败：{membersErrObj instanceof Error ? membersErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchMembers()} className="underline ml-1 cursor-pointer">
                    重试
                  </button>
                </div>
              ) : membersLoading && !membersRes ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">
                  正在加载成员构成与水位…
                </div>
              ) : (
                <>
                  <div className="grid grid-cols-3 gap-2.5">
                    <div className="rounded-xl bg-[var(--bg-surface-alt)]/70 p-3">
                      <div className="text-[11px] text-[var(--text-tertiary)]">正常活跃</div>
                      <div className="mt-1 text-[18px] font-semibold font-mono-num text-[var(--sem-green)]">
                        {memberSummary.activeCount}
                      </div>
                    </div>
                    <div className="rounded-xl bg-[var(--bg-surface-alt)]/70 p-3">
                      <div className="text-[11px] text-[var(--text-tertiary)]">待审批</div>
                      <div className="mt-1 text-[18px] font-semibold font-mono-num text-[var(--sem-amber)]">
                        {memberSummary.pendingCount}
                      </div>
                    </div>
                    <div className="rounded-xl bg-[var(--bg-surface-alt)]/70 p-3">
                      <div className="text-[11px] text-[var(--text-tertiary)]">已停用</div>
                      <div className="mt-1 text-[18px] font-semibold font-mono-num text-[var(--text-secondary)]">
                        {memberSummary.disabledCount}
                      </div>
                    </div>
                  </div>

                  <div className="rounded-xl border border-[var(--border-hairline)] p-3.5 flex items-center justify-between gap-3">
                    <div>
                      <div className="text-[11px] text-[var(--text-tertiary)]">团队本周累计实扣</div>
                      <div className="text-[18px] font-semibold font-mono-num text-[var(--text-primary)] mt-0.5">
                        {formatUsd(memberSummary.totalUsage7d)}
                      </div>
                    </div>
                    <div className="text-right">
                      <div className="text-[11px] text-[var(--text-tertiary)]">今日实扣</div>
                      <div className="text-[14px] font-medium font-mono-num text-[var(--text-secondary)] mt-0.5">
                        {formatUsd(memberSummary.totalUsage1d)}
                      </div>
                    </div>
                  </div>

                  <div className="flex flex-col gap-2">
                    <div className="text-[12px] font-medium text-[var(--text-secondary)]">
                      高水位成员提醒
                    </div>
                    {memberSummary.highUsageMembers.length === 0 ? (
                      <div className="rounded-xl bg-[var(--sem-green-bg)] text-[var(--sem-green)] px-3.5 py-3 text-[12px] flex items-center gap-2">
                        <CheckCircle2 className="w-4 h-4 shrink-0" />
                        <span>当前所有活跃成员 7d 额度水位均低于 80%，运行健康。</span>
                      </div>
                    ) : (
                      <div className="flex flex-col gap-2">
                        {memberSummary.highUsageMembers.map(({ member, ratio7d }) => (
                          <div
                            key={member.user_id}
                            className="rounded-xl border border-[var(--sem-amber)]/30 bg-[var(--sem-amber-bg)]/50 px-3 py-2 flex items-center justify-between gap-2 text-[12px]"
                          >
                            <div className="min-w-0 flex items-center gap-2">
                              <AlertCircle className="w-3.5 h-3.5 text-[var(--sem-amber)] shrink-0" />
                              <span className="font-medium truncate">{member.username || member.email}</span>
                            </div>
                            <span className="font-mono-num font-semibold text-[var(--sem-amber)] shrink-0">
                              {Math.round(ratio7d * 100)}%
                            </span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {/* Members Tab */}
      {tab === 'members' && (
        <div className="flex flex-col gap-4">
          <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
            <div className="relative flex-1 min-w-[200px]">
              <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
              <input
                value={memberSearch}
                onChange={(e) => setMemberSearch(e.target.value)}
                placeholder="搜索成员名称或邮箱…"
                className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
              />
              {memberSearch && (
                <button
                  type="button"
                  aria-label="清空成员搜索"
                  onClick={() => setMemberSearch('')}
                  className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" />
                </button>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-1.5">
              {(
                [
                  ['all', `全部 (${members.length})`],
                  ['active', `正常 (${memberSummary.activeCount})`],
                  ['pending', `待审批 (${memberSummary.pendingCount})`],
                  ['disabled', `已停用 (${memberSummary.disabledCount})`],
                ] as const
              ).map(([key, label]) => (
                <button
                  key={key}
                  type="button"
                  aria-pressed={memberStatusFilter === key}
                  onClick={() => setMemberStatusFilter(key)}
                  className={`px-3 py-1 rounded-full text-[12px] font-medium transition-colors cursor-pointer ${
                    memberStatusFilter === key
                      ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                      : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          <div className="g-card overflow-x-auto">
            <table aria-label="团队成员列表" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">成员</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">角色 / 状态</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">并发上限</th>
                  <th scope="col" className="py-2.5 px-4 font-medium min-w-[260px]">1d / 7d 额度消耗</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">最近活跃</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {membersError ? (
                  <tr>
                    <td colSpan={5} className="py-10 text-center text-[var(--sem-red)]">
                      加载团队成员失败：{membersErrObj instanceof Error ? membersErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchMembers()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : membersLoading ? (
                  <tr>
                    <td colSpan={5} className="py-10 text-center text-[var(--text-secondary)]">
                      加载团队成员中…
                    </td>
                  </tr>
                ) : members.length === 0 ? (
                  <tr>
                    <td colSpan={5}>
                      <EmptyState
                        icon={<Users className="w-5 h-5" />}
                        title="暂无团队成员"
                        description="目前该团队下还没有成员记录。"
                      />
                    </td>
                  </tr>
                ) : filteredMembers.length === 0 ? (
                  <tr>
                    <td colSpan={5}>
                      <EmptyState
                        icon={<Search className="w-5 h-5" />}
                        title="未找到匹配的团队成员"
                        description="请调整搜索关键词或状态筛选条件。"
                        action={
                          <button
                            type="button"
                            onClick={() => {
                              setMemberSearch('');
                              setMemberStatusFilter('all');
                            }}
                            className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
                          >
                            清空筛选
                          </button>
                        }
                      />
                    </td>
                  </tr>
                ) : (
                  filteredMembers.map((m) => {
                    const isPending = m.join_status === 'pending';
                    const isDisabled = m.status === 'disabled';
                    const statusLabel = isDisabled
                      ? '账号已停用'
                      : m.join_status === 'active'
                        ? '正常'
                        : isPending
                          ? '待审批'
                          : m.join_status || '—';
                    const statusTone = isDisabled
                      ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                      : isPending
                        ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]'
                        : 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]';
                    return (
                      <tr key={m.user_id} className="hover:bg-[var(--bg-surface-hover)]">
                        <td className="py-3 px-4">
                          <div className="flex items-center gap-2.5">
                            <span className="w-8 h-8 rounded-full bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)] text-[12px] font-semibold inline-flex items-center justify-center shrink-0">
                              {memberInitial(m.username, m.email)}
                            </span>
                            <div className="min-w-0">
                              <div className="font-medium truncate">{m.username || '—'}</div>
                              <div className="font-mono-num text-[11px] text-[var(--text-tertiary)] truncate">
                                {m.email || '—'}
                              </div>
                            </div>
                          </div>
                        </td>
                        <td className="py-3 px-4 whitespace-nowrap">
                          <div className="inline-flex items-center gap-1.5">
                            <span
                              className={`px-2 py-0.5 rounded-full text-[11px] font-medium ${
                                m.team_role === 'tl'
                                  ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                                  : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                              }`}
                            >
                              {m.team_role === 'tl' ? '团队 TL' : '成员'}
                            </span>
                            <span className={`px-2 py-0.5 rounded-full text-[11px] font-medium ${statusTone}`}>
                              {statusLabel}
                            </span>
                          </div>
                        </td>
                        <td className="py-3 px-4 font-mono-num text-[12px] whitespace-nowrap text-[var(--text-secondary)]">
                          {isPending ? '—' : `${m.concurrency_limit ?? 0} 并发`}
                        </td>
                        <td className="py-3 px-4">
                          {isPending ? (
                            <span className="inline-flex items-center px-2.5 py-0.5 rounded-full text-[11px] bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]">
                              待审批，审批后自动下发默认额度
                            </span>
                          ) : (
                            <div className="flex flex-col gap-1">
                              <QuotaBar
                                compact
                                label="1d"
                                used={toNum(m.usage_1d)}
                                limit={parseLimit(m.quota_limit_1d)}
                              />
                              <QuotaBar
                                compact
                                label="7d"
                                used={toNum(m.usage_7d)}
                                limit={parseLimit(m.quota_limit_7d)}
                              />
                            </div>
                          )}
                        </td>
                        <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                          <RelativeTime iso={m.last_active_at} />
                        </td>
                      </tr>
                    );
                  })
                )}
              </tbody>
            </table>
          </div>
        </div>
      )}

      {/* Usage & Errors Tab */}
      {tab === 'logs' && (
        <div className="flex flex-col gap-4">
          <div className="g-card p-4 flex flex-col gap-3">
            <div
              className={`grid grid-cols-1 sm:grid-cols-2 ${
                logSubTab === 'usage' ? 'lg:grid-cols-5' : 'lg:grid-cols-4'
              } gap-3`}
            >
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                成员
                <select
                  value={logUserId}
                  onChange={(e) => {
                    setLogUserId(e.target.value);
                    setLogPage(1);
                    setErrPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部成员</option>
                  {hasGhostUser && (
                    <option value={logUserId}>已离队或不在列表中的成员 (#{logUserId})</option>
                  )}
                  {members.map((m) => (
                    <option key={m.user_id} value={String(m.user_id)}>
                      {m.username} ({m.email})
                    </option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                模型
                <select
                  value={logModel}
                  onChange={(e) => {
                    setLogModel(e.target.value);
                    setLogPage(1);
                    setErrPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部模型</option>
                  {teamModelOptions.map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                端点
                <select
                  value={logEndpoint}
                  onChange={(e) => {
                    setLogEndpoint(e.target.value);
                    setLogPage(1);
                    setErrPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部端点</option>
                  {teamEndpointOptions.map((ep) => (
                    <option key={ep} value={ep}>
                      {ep}
                    </option>
                  ))}
                </select>
              </label>
              {logSubTab === 'usage' && (
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  请求类型
                  <select
                    value={logStream}
                    onChange={(e) => {
                      setLogStream(e.target.value as 'all' | 'true' | 'false');
                      setLogPage(1);
                    }}
                    className="g-input text-[13px]"
                  >
                    <option value="all">全部类型</option>
                    <option value="true">流式</option>
                    <option value="false">非流式</option>
                  </select>
                </label>
              )}
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                时间范围
                <select
                  value={logRange}
                  onChange={(e) => {
                    setLogRange(e.target.value as 'all' | '24h' | '7d' | '30d');
                    setLogPage(1);
                    setErrPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="24h">最近 24 小时</option>
                  <option value="7d">最近 7 天</option>
                  <option value="30d">最近 30 天</option>
                  <option value="all">全部时间</option>
                </select>
              </label>
            </div>
            {logSubTab === 'errors' && (
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-3 pt-2 border-t border-[var(--border-hairline)]">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  状态码
                  <select
                    aria-label="按团队错误状态码筛选"
                    value={errStatusCode}
                    onChange={(e) => {
                      setErrStatusCode(e.target.value);
                      setErrPage(1);
                    }}
                    className="g-input text-[13px]"
                  >
                    <option value="">全部状态码</option>
                    {DIAGNOSTIC_STATUS_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  错误分类
                  <select
                    aria-label="按团队错误分类筛选"
                    value={errCategory}
                    onChange={(e) => {
                      setErrCategory(e.target.value);
                      setErrPage(1);
                    }}
                    className="g-input text-[13px]"
                  >
                    <option value="">全部错误分类</option>
                    {DIAGNOSTIC_CATEGORY_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  Request ID 追踪
                  <div className="relative">
                    <Search className="w-3.5 h-3.5 text-[var(--text-tertiary)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
                    <input
                      aria-label="按团队错误 Request ID 搜索"
                      value={errRequestId}
                      onChange={(e) => setErrRequestId(e.target.value)}
                      placeholder="粘贴 req_... 快速定位"
                      className="g-input w-full pl-8 text-[13px] font-mono-num"
                    />
                  </div>
                </label>
              </div>
            )}
            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              <div className="flex flex-wrap items-center gap-2 text-[12px] text-[var(--text-tertiary)] font-mono-num">
                <span>
                  {hasUsageData
                    ? `共 ${teamLogTotal} 条调用记录`
                    : usageError
                      ? '调用记录加载失败'
                      : '调用记录加载中…'}{' '}
                  ·{' '}
                  {hasErrData
                    ? `${teamErrTotal} 条错误记录`
                    : errError
                      ? '错误记录加载失败'
                      : '错误记录加载中…'}
                </span>
                {logSubTab === 'usage' && errBadgeHasCount && (
                  <button
                    type="button"
                    onClick={() => selectLogSubTab('errors')}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-sans font-medium bg-[var(--sem-red-bg)] text-[var(--sem-red)] hover:opacity-85 cursor-pointer"
                  >
                    <AlertCircle className="w-3 h-3" />
                    查看 {teamErrTotal} 条错误诊断{hasHiddenTeamErrFilter ? '（已筛选）' : ''}
                  </button>
                )}
                {logSubTab === 'usage' && errBadgeIsError && (
                  <button
                    type="button"
                    onClick={() => selectLogSubTab('errors')}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-sans font-medium bg-[var(--sem-red-bg)] text-[var(--sem-red)] hover:opacity-85 cursor-pointer"
                  >
                    <AlertCircle className="w-3 h-3" />
                    查看错误诊断异常
                  </button>
                )}
              </div>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => {
                    void refetchTeamUsage();
                    void refetchTeamErrors();
                  }}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RefreshCw className={`w-3.5 h-3.5 ${usageFetching || errFetching ? 'animate-spin' : ''}`} />
                  刷新全部
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setLogUserId('');
                    setLogModel('');
                    setLogEndpoint('');
                    setLogStream('all');
                    setLogRange('7d');
                    setLogPage(1);
                    setErrPage(1);
                    setErrStatusCode('');
                    setErrCategory('');
                    setErrRequestId('');
                    setDebouncedErrRequestId('');
                  }}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RotateCcw className="w-3.5 h-3.5" />
                  重置
                </button>
              </div>
            </div>
          </div>

          {logSubTab === 'usage' ? (
            <div
              role="tabpanel"
              id="team-logs-panel-usage"
              aria-labelledby="team-logs-tab-usage"
              className="g-card overflow-x-auto"
            >
              <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold flex items-center justify-between gap-2">
                <span>团队调用明细</span>
                <span className="text-[12px] font-normal font-mono-num text-[var(--text-tertiary)]">
                  {hasUsageData ? `共 ${teamLogTotal} 条` : usageError ? '加载失败' : '加载中…'}
                </span>
              </div>
              <table aria-label="团队调用明细" className="w-full text-left border-collapse text-[13px]">
                <thead>
                  <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                    <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">成员</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">模型 / 类型</th>
                    <th scope="col" className="py-2.5 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                    <th scope="col" className="py-2.5 px-4 font-medium text-right">TTFT / 耗时</th>
                    <th scope="col" className="py-2.5 px-4 font-medium text-right">实扣</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border-hairline)]">
                  {usageError ? (
                    <tr>
                      <td colSpan={6} className="py-8 text-center text-[var(--sem-red)]">
                        加载团队调用记录失败：{usageErrObj instanceof Error ? usageErrObj.message : '请重试'}{' '}
                        <button type="button" onClick={() => void refetchTeamUsage()} className="underline ml-2 cursor-pointer">
                          重试
                        </button>
                      </td>
                    </tr>
                  ) : usageLoading ? (
                    <tr>
                      <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                        加载团队调用记录中…
                      </td>
                    </tr>
                  ) : (usageRes?.items ?? []).length === 0 ? (
                    <tr>
                      <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                        未找到匹配的团队调用记录
                      </td>
                    </tr>
                  ) : (
                    (usageRes?.items ?? []).map((it) => (
                      <tr key={it.id} className="hover:bg-[var(--bg-surface-hover)]">
                        <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                          <RelativeTime iso={it.created_at} />
                        </td>
                        <td className="py-2.5 px-4 text-[12px]">
                          <div className="font-medium">{it.username || '—'}</div>
                          <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                            {it.user_email || '—'}
                          </div>
                        </td>
                        <td className="py-2.5 px-4 font-mono-num whitespace-nowrap">
                          <div className="inline-flex items-center gap-1.5">
                            <span>{it.model || '—'}</span>
                            <span className="px-1.5 py-0.5 rounded-full text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                              {it.stream ? '流式' : '非流式'}
                            </span>
                          </div>
                        </td>
                        <td className="py-2.5 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                          {formatCompactNumber(it.input_tokens ?? 0)} /{' '}
                          <span className="text-[var(--sem-green)]">
                            {formatCompactNumber(it.cache_read_tokens ?? 0)}
                          </span>{' '}
                          / {formatCompactNumber(it.output_tokens ?? 0)}
                        </td>
                        <td className="py-2.5 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                          {formatDurationMs(it.first_token_ms)} / {formatDurationMs(it.duration_ms)}
                        </td>
                        <td className="py-2.5 px-4 font-mono-num text-right font-medium whitespace-nowrap">
                          {formatUsd(it.actual_cost ?? '0', 4)}
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
              {(teamLogPages > 1 || logPage > 1) && (
                <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                  <span className="font-mono-num">
                    第 {logPage} / {teamLogPages} 页（共 {teamLogTotal} 条）
                  </span>
                  <div className="flex items-center gap-1.5">
                    <button
                      type="button"
                      disabled={logPage <= 1 || usagePlaceholder}
                      onClick={() => setLogPage((p) => Math.max(1, p - 1))}
                      className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                    >
                      <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                    </button>
                    <button
                      type="button"
                      disabled={logPage >= teamLogPages || usagePlaceholder}
                      onClick={() => setLogPage((p) => Math.min(teamLogPages, p + 1))}
                      className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                    >
                      下一页 <ChevronRight className="w-3.5 h-3.5" />
                    </button>
                  </div>
                </div>
              )}
            </div>
          ) : (
            <div
              role="tabpanel"
              id="team-logs-panel-errors"
              aria-labelledby="team-logs-tab-errors"
              className="g-card overflow-x-auto"
            >
              <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-baseline gap-2">
                  <span>团队错误诊断</span>
                  <span className="text-[11px] font-normal text-[var(--text-tertiary)]">
                    按上方「成员」「模型」「端点」与「时间范围」筛选，点击任意行查看完整诊断详情
                  </span>
                </div>
                <span className="text-[12px] font-normal font-mono-num text-[var(--text-tertiary)]">
                  {hasErrData ? `共 ${teamErrTotal} 条` : errError ? '加载失败' : '加载中…'}
                </span>
              </div>
              <table aria-label="团队错误诊断" className="w-full text-left border-collapse text-[13px]">
                <thead>
                  <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                    <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">成员 / 密钥</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">模型 / 端点</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">状态与归因</th>
                    <th scope="col" className="py-2.5 px-4 font-medium">诊断信息</th>
                    <th scope="col" className="py-2.5 px-4 font-medium text-right">详情</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border-hairline)]">
                  {errError ? (
                    <tr>
                      <td colSpan={6} className="py-8 text-center text-[var(--sem-red)]">
                        加载团队错误记录失败：{errErrObj instanceof Error ? errErrObj.message : '请重试'}{' '}
                        <button type="button" onClick={() => void refetchTeamErrors()} className="underline ml-2 cursor-pointer">
                          重试
                        </button>
                      </td>
                    </tr>
                  ) : errLoading ? (
                    <tr>
                      <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                        加载团队错误记录中…
                      </td>
                    </tr>
                  ) : (errRes?.items ?? []).length === 0 ? (
                    <tr>
                      <td colSpan={6}>
                        <EmptyState
                          icon={<CheckCircle2 className="w-5 h-5 text-[var(--sem-green)]" />}
                          title="无错误记录"
                          description="当前筛选范围内未检测到团队异常请求。"
                        />
                      </td>
                    </tr>
                  ) : (
                    (errRes?.items ?? []).map((e) => {
                      const catCode = resolveErrorCategoryCode(e);
                      const catMeta = getErrorCategoryMeta(catCode, e.status_code);
                      const phaseMeta = getErrorPhaseMeta(e.error_phase);
                      const keyLabel =
                        e.api_key_name || (e.api_key_id != null ? `Key #${e.api_key_id}` : null);
                      const uaSummary = e.user_agent ? summarizeUserAgent(e.user_agent) : null;
                      return (
                        <tr
                          key={e.id}
                          onClick={() => {
                            if (hasActiveTextSelection()) return;
                            setSelectedErr(e);
                          }}
                          className="hover:bg-[var(--bg-surface-hover)] cursor-pointer align-top"
                        >
                          <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                            <RelativeTime iso={e.created_at} />
                          </td>
                          <td className="py-2.5 px-4 text-[12px]">
                            <div className="font-medium text-[var(--text-primary)]">
                              {e.username || e.user_email || '—'}
                            </div>
                            {e.username && e.user_email && (
                              <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                                {e.user_email}
                              </div>
                            )}
                            {(keyLabel || e.group_name) && (
                              <div className="mt-0.5 flex flex-wrap items-center gap-1 text-[10px]">
                                {keyLabel && (
                                  <span className="px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                                    {keyLabel}
                                  </span>
                                )}
                                {e.group_name && (
                                  <span className="px-1.5 py-0.5 rounded bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]">
                                    {e.group_name}
                                  </span>
                                )}
                              </div>
                            )}
                          </td>
                          <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">
                            <div className="flex flex-col gap-0.5">
                              <span>{e.model || '—'}</span>
                              {e.endpoint && (
                                <span className="text-[11px] text-[var(--text-tertiary)]">
                                  {e.endpoint}
                                </span>
                              )}
                            </div>
                          </td>
                          <td className="py-2.5 px-4 whitespace-nowrap">
                            <div className="flex flex-col gap-1">
                              <div className="inline-flex flex-wrap items-center gap-1.5">
                                <span
                                  className={`font-mono-num text-[11px] font-medium px-2 py-0.5 rounded-full ${diagnosticToneBadgeClass(catMeta.tone)}`}
                                >
                                  {e.status_code ?? '—'} · {catMeta.label}
                                </span>
                                {typeof e.duration_ms === 'number' && e.duration_ms > 0 && (
                                  <span className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                                    {formatDurationMs(e.duration_ms)}
                                  </span>
                                )}
                              </div>
                              <div className="inline-flex items-center gap-1.5 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                                <span>{e.error_phase ? phaseMeta.label : e.category || 'error'}</span>
                                <span>· {catCode}</span>
                              </div>
                            </div>
                          </td>
                          <td className="py-2.5 px-4 min-w-[240px] break-words">
                            <div className="text-[var(--text-primary)]">{e.message || '—'}</div>
                            <div className="mt-0.5 text-[11px] text-[var(--text-secondary)]">
                              {catMeta.userHint}
                            </div>
                            {(e.request_id || uaSummary) && (
                              <div className="mt-1 flex flex-wrap items-center gap-2 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                                {e.request_id && (
                                  <button
                                    type="button"
                                    onClick={(ev) => {
                                      ev.stopPropagation();
                                      void copyToClipboard(e.request_id).then((ok) => {
                                        if (ok) toast.success('已复制 Request ID');
                                        else toast.error('复制失败');
                                      });
                                    }}
                                    title="点击复制 Request ID"
                                    className="inline-flex items-center gap-1 hover:text-[var(--brand-primary)] cursor-pointer"
                                  >
                                    <span>{e.request_id}</span>
                                    <Copy className="w-3 h-3" />
                                  </button>
                                )}
                                {uaSummary && <span>· {uaSummary}</span>}
                              </div>
                            )}
                          </td>
                          <td className="py-2.5 px-4 text-right whitespace-nowrap">
                            <button
                              type="button"
                              onClick={(ev) => {
                                ev.stopPropagation();
                                setSelectedErr(e);
                              }}
                              aria-label={`查看团队错误 ${e.request_id || e.id} 详情`}
                              className="g-btn-outline px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer"
                            >
                              <Eye className="w-3 h-3" />
                              详情
                            </button>
                          </td>
                        </tr>
                      );
                    })
                  )}
                </tbody>
              </table>
              {(teamErrPages > 1 || errPage > 1) && (
                <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                  <span className="font-mono-num">
                    第 {errPage} / {teamErrPages} 页（共 {teamErrTotal} 条）
                  </span>
                  <div className="flex items-center gap-1.5">
                    <button
                      type="button"
                      disabled={errPage <= 1 || errPlaceholder}
                      onClick={() => setErrPage((p) => Math.max(1, p - 1))}
                      className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                    >
                      <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                    </button>
                    <button
                      type="button"
                      disabled={errPage >= teamErrPages || errPlaceholder}
                      onClick={() => setErrPage((p) => Math.min(teamErrPages, p + 1))}
                      className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                    >
                      下一页 <ChevronRight className="w-3.5 h-3.5" />
                    </button>
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      )}

      <ErrorDiagnosticModal
        item={selectedErr}
        audience="team"
        onClose={() => setSelectedErr(null)}
      />
    </div>
  );
}
