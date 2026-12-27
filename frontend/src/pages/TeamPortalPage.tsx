import { useEffect, useMemo, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import {
  Activity,
  ChevronLeft,
  ChevronRight,
  DollarSign,
  Eye,
  KeyRound,
  RefreshCw,
  RotateCcw,
  Server,
  Users,
} from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import { EmptyState } from '../components/EmptyState';
import { KpiCard } from '../components/KpiCard';
import { QuotaBar } from '../components/QuotaBar';
import { RelativeTime } from '../components/RelativeTime';
import type {
  ApiKeyItem,
  ErrorLogItem,
  TeamMemberItem,
  TeamOverviewResponse,
  TeamPoolItem,
  UsageLogItem,
} from '../types';
import {
  formatCompactNumber,
  formatDurationMs,
  formatMultiplier,
  formatUsd,
  parseLimit,
  sortApiKeysByUsage,
  toNum,
} from '../utils/format';

export type TeamViewTab = 'overview' | 'members' | 'keys' | 'logs' | 'pools';

const ERR_PAGE_SIZE = 30;
const USAGE_PAGE_SIZE = 30;

/**
 * STRICTLY READ-ONLY Team Lead Portal:
 * Zero mutation buttons, zero plaintext keys, strictly anonymized pool health.
 */
export function TeamPortalPage({
  teamId,
  tab,
}: {
  teamId: number;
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

  const {
    data: keysRes,
    isLoading: keysLoading,
    isFetching: keysFetching,
    isError: keysError,
    error: keysErrObj,
    refetch: refetchKeys,
  } = useQuery<{ keys: ApiKeyItem[] }>({
    queryKey: ['team-keys', teamId],
    queryFn: ({ signal }) => apiFetch<{ keys: ApiKeyItem[] }>(`/api/v1/team/${teamId}/keys`, { signal }),
    enabled: hasToken && (tab === 'keys' || tab === 'logs'),
  });

  const sortedTeamKeys = useMemo(
    () => sortApiKeysByUsage(keysRes?.keys ?? []),
    [keysRes?.keys],
  );

  const [logUserId, setLogUserId] = useState('');
  const [logKeyId, setLogKeyId] = useState('');
  const [logModel, setLogModel] = useState('');
  const [logEndpoint, setLogEndpoint] = useState('');
  const [logStream, setLogStream] = useState<'all' | 'true' | 'false'>('all');
  const [logRange, setLogRange] = useState<'all' | '24h' | '7d' | '30d'>('7d');
  const [logPage, setLogPage] = useState(1);
  const [errPage, setErrPage] = useState(1);
  const [cachedLogModels, setCachedLogModels] = useState<string[]>([]);
  const [cachedLogEndpoints, setCachedLogEndpoints] = useState<string[]>([]);

  useEffect(() => {
    setCachedLogModels([]);
    setCachedLogEndpoints([]);
    setLogUserId('');
    setLogKeyId('');
    setLogModel('');
    setLogEndpoint('');
    setLogPage(1);
    setErrPage(1);
  }, [teamId]);

  const buildTeamUsageParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(logPage));
    p.set('page_size', String(USAGE_PAGE_SIZE));
    p.set('range', logRange);
    if (logUserId) p.set('user_id', logUserId);
    if (logKeyId) p.set('api_key_id', logKeyId);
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
    queryKey: ['team-usage', teamId, logPage, logRange, logUserId, logKeyId, logModel, logEndpoint, logStream],
    queryFn: ({ signal }) =>
      apiFetch(`/api/v1/team/${teamId}/usage?${buildTeamUsageParams()}`, { signal }),
    enabled: hasToken && tab === 'logs',
    // Keep previous data ONLY when staying on the same teamId (R2-160)
    placeholderData: (prev, prevQuery) =>
      prevQuery?.queryKey[1] === teamId ? prev : undefined,
  });

  useEffect(() => {
    if (usageRes?.filter_options?.models) setCachedLogModels(usageRes.filter_options.models);
    if (usageRes?.filter_options?.endpoints) setCachedLogEndpoints(usageRes.filter_options.endpoints);
  }, [usageRes?.filter_options]);

  const members = membersRes?.members ?? [];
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
  const hasGhostKey = Boolean(logKeyId) && !sortedTeamKeys.some((k) => String(k.id) === logKeyId);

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
    queryKey: ['team-errors', teamId, errPage, logRange, logUserId],
    queryFn: ({ signal }) =>
      apiFetch(`/api/v1/team/${teamId}/errors?${buildTeamErrorParams()}`, { signal }),
    enabled: hasToken && tab === 'logs',
    placeholderData: (prev, prevQuery) =>
      prevQuery?.queryKey[1] === teamId ? prev : undefined,
  });

  const teamLogTotal = usageRes?.total ?? (usageRes?.items?.length ?? 0);
  const teamLogPages = Math.max(1, Math.ceil(teamLogTotal / USAGE_PAGE_SIZE));
  const teamErrTotal = errRes?.total ?? (errRes?.items?.length ?? 0);
  const teamErrPages = Math.max(1, Math.ceil(teamErrTotal / ERR_PAGE_SIZE));

  // Auto-clamp pages if filtered totals drop (R2-091)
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

  const {
    data: poolsRes,
    isLoading: poolsLoading,
    isFetching: poolsFetching,
    isError: poolsError,
    error: poolsErrObj,
    refetch: refetchPools,
  } = useQuery<{ pools: TeamPoolItem[] }>({
    queryKey: ['team-pools', teamId],
    queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/pools`, { signal }),
    enabled: hasToken && (tab === 'pools' || tab === 'overview'),
    staleTime: 30_000,
  });

  const activeRankedMembers = useMemo(
    () =>
      members
        .filter((m) => m.status !== 'disabled' && m.join_status === 'active')
        .sort((a, b) => toNum(b.usage_7d) - toNum(a.usage_7d))
        .slice(0, 6),
    [members],
  );

  const TAB_TITLES: Record<typeof tab, string> = {
    overview: '团队总览',
    members: '团队成员',
    keys: '团队 Key',
    logs: '团队调用与错误',
    pools: '号池健康',
  };

  const handleRefreshCurrentTab = () => {
    if (tab === 'overview') {
      void refetchOverview();
      void refetchMembers();
      void refetchPools();
    } else if (tab === 'members') {
      void refetchMembers();
    } else if (tab === 'keys') {
      void refetchKeys();
    } else if (tab === 'logs') {
      void refetchTeamUsage();
      void refetchTeamErrors();
    } else if (tab === 'pools') {
      void refetchPools();
    }
  };

  const isTabFetching =
    (tab === 'overview' && (overviewFetching || membersFetching || poolsFetching)) ||
    (tab === 'members' && membersFetching) ||
    (tab === 'keys' && keysFetching) ||
    (tab === 'logs' && (usageFetching || errFetching)) ||
    (tab === 'pools' && poolsFetching);

  return (
    <div className="flex flex-col gap-5" data-testid="team-tl-readonly-view">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <h1 className="text-[22px] font-semibold tracking-tight">{TAB_TITLES[tab]}</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5 text-pretty">
            查看本团队全员额度、掩码 Key、调用诊断与号池健康水位（无跨团队数据、无写操作权限）
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          <span className="inline-flex items-center gap-1.5 px-3 py-1 rounded-full text-[12px] font-medium bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] whitespace-nowrap">
            <Eye className="w-3.5 h-3.5" />
            团队 TL · 仅查看（只读）
          </span>
          <button
            type="button"
            onClick={handleRefreshCurrentTab}
            className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${isTabFetching ? 'animate-spin' : ''}`} />
            刷新
          </button>
        </div>
      </div>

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
          <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
            <div className="g-card p-5 h-56 g-skeleton" />
            <div className="g-card p-5 h-56 g-skeleton" />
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
              value={formatCompactNumber(overview.last_24h?.requests ?? 0)}
              subtext={`错误 ${formatCompactNumber(overview.last_24h?.errors ?? 0)}`}
              icon={<Activity className="w-4 h-4" />}
              accent="green"
            />
            <KpiCard
              label="24h 总 Tokens"
              value={formatCompactNumber(overview.last_24h?.total_tokens ?? 0)}
              subtext={`真实 ${formatCompactNumber(overview.last_24h?.real_tokens ?? 0)}`}
              icon={<KeyRound className="w-4 h-4" />}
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

          <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
            <div className="g-card p-5 flex flex-col gap-3">
              <div className="flex items-center justify-between">
                <div className="text-[14px] font-semibold">活跃成员 7d 额度消耗排行</div>
                <span className="text-[11px] text-[var(--text-tertiary)]">
                  共 {members.filter((m) => m.status !== 'disabled' && m.join_status === 'active').length} 位活跃成员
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
                <div className="flex flex-col gap-2.5">
                  {activeRankedMembers.map((m) => (
                    <div
                      key={m.user_id}
                      className="flex flex-col sm:flex-row sm:items-center justify-between gap-2 sm:gap-4 py-2 border-b border-[var(--border-hairline)] last:border-b-0"
                    >
                      <div className="min-w-0 flex-1">
                        <div title={m.username} className="text-[13px] font-medium truncate">
                          {m.username || '—'}
                        </div>
                        <div title={m.email} className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate">
                          {m.email || '—'}
                        </div>
                      </div>
                      <div className="w-full sm:w-64 shrink-0">
                        <QuotaBar
                          compact
                          label="7d"
                          used={toNum(m.usage_7d)}
                          limit={parseLimit(m.quota_limit_7d)}
                        />
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>

            <div className="g-card p-5 flex flex-col gap-3">
              <div className="flex items-center justify-between">
                <div className="text-[14px] font-semibold">绑定路由池健康速览</div>
                <span className="text-[11px] text-[var(--text-tertiary)]">
                  共 {(poolsRes?.pools ?? []).length} 个路由池
                </span>
              </div>
              {poolsError ? (
                <div className="text-[12px] text-[var(--sem-red)] py-6 text-center">
                  加载号池失败：{poolsErrObj instanceof Error ? poolsErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchPools()} className="underline ml-1 cursor-pointer">
                    重试
                  </button>
                </div>
              ) : poolsLoading && !poolsRes ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">正在加载号池健康…</div>
              ) : (poolsRes?.pools ?? []).length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">暂未分配可用路由池</div>
              ) : (
                <div className="flex flex-col gap-3">
                  {(poolsRes?.pools ?? []).map((p) => (
                    <div
                      key={p.group_id}
                      className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-3 flex flex-col gap-2"
                    >
                      <div className="flex items-center justify-between text-[13px]">
                        <span className="font-medium">{p.group_name}</span>
                        <span className="font-mono-num text-[11px] text-[var(--text-secondary)]">
                          {formatMultiplier(p.rate_multiplier)} · {p.nodes.length} 节点
                        </span>
                      </div>
                      <div className="flex flex-wrap gap-2">
                        {p.nodes.map((n) => (
                          <div
                            key={n.alias}
                            className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-hairline)] text-[11px]"
                          >
                            <span className="font-mono-num">{n.alias}</span>
                            <AccountStatusBadge status={n.runtime_status} />
                          </div>
                        ))}
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {tab === 'members' && (
        <div className="g-card overflow-x-auto">
          <table aria-label="团队成员列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">成员</th>
                <th scope="col" className="py-2.5 px-4 font-medium">角色 / 状态</th>
                <th scope="col" className="py-2.5 px-4 font-medium">Key 数 / 并发</th>
                <th scope="col" className="py-2.5 px-4 font-medium min-w-[240px]">1d / 7d 消耗</th>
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
              ) : (
                members.map((m) => {
                  const isPending = m.join_status === 'pending';
                  const statusLabel =
                    m.status === 'disabled'
                      ? '账号已停用'
                      : m.join_status === 'active'
                        ? '正常'
                        : m.join_status === 'pending'
                          ? '待审批'
                          : m.join_status || '—';
                  return (
                    <tr key={m.user_id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-3 px-4">
                        <div className="font-medium">{m.username || '—'}</div>
                        <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                          {m.email || '—'}
                        </div>
                      </td>
                      <td className="py-3 px-4 whitespace-nowrap">
                        <span className="px-2 py-0.5 rounded-full text-[11px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                          {m.team_role === 'tl' ? '团队 TL' : '成员'} · {statusLabel}
                        </span>
                      </td>
                      <td className="py-3 px-4 font-mono-num text-[12px] whitespace-nowrap">
                        {m.key_count ?? 0} 个 Key · 并发 {m.concurrency_limit ?? 0}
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
      )}

      {tab === 'keys' && (
        <div className="g-card overflow-x-auto">
          <table aria-label="团队 API Key 列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">归属成员</th>
                <th scope="col" className="py-2.5 px-4 font-medium">Key 名称与掩码</th>
                <th scope="col" className="py-2.5 px-4 font-medium">路由池</th>
                <th scope="col" className="py-2.5 px-4 font-medium min-w-[240px]">1d / 7d 消耗</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">最近使用</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {keysError ? (
                <tr>
                  <td colSpan={5} className="py-10 text-center text-[var(--sem-red)]">
                    加载团队 Key 失败：{keysErrObj instanceof Error ? keysErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchKeys()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : keysLoading ? (
                <tr>
                  <td colSpan={5} className="py-10 text-center text-[var(--text-secondary)]">
                    加载团队 Key 中…
                  </td>
                </tr>
              ) : sortedTeamKeys.length === 0 ? (
                <tr>
                  <td colSpan={5}>
                    <EmptyState
                      icon={<KeyRound className="w-5 h-5" />}
                      title="暂无团队 API Key"
                      description="成员创建 API Key 后，其掩码与消耗水位将汇总展示于此。"
                    />
                  </td>
                </tr>
              ) : (
                sortedTeamKeys.map((k) => (
                  <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4">
                      <div className="font-medium">{k.username || '—'}</div>
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                        {k.user_email || '—'}
                      </div>
                    </td>
                    <td className="py-3 px-4">
                      <div className="font-medium">{k.name}</div>
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                        {k.masked_key}
                      </div>
                    </td>
                    <td className="py-3 px-4 text-[var(--text-secondary)]">{k.group_name || '—'}</td>
                    <td className="py-3 px-4">
                      <div className="flex flex-col gap-1">
                        <QuotaBar compact label="1d" used={toNum(k.usage_1d)} limit={parseLimit(k.rate_limit_1d)} />
                        <QuotaBar compact label="7d" used={toNum(k.usage_7d)} limit={parseLimit(k.rate_limit_7d)} />
                      </div>
                    </td>
                    <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                      <RelativeTime iso={k.last_used_at} />
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      )}

      {tab === 'logs' && (
        <div className="flex flex-col gap-4">
          <div className="g-card p-4 flex flex-col gap-3">
            <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-6 gap-3">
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
                API 密钥
                <select
                  value={logKeyId}
                  onChange={(e) => {
                    setLogKeyId(e.target.value);
                    setLogPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部 API 密钥</option>
                  {hasGhostKey && (
                    <option value={logKeyId}>已删除或不在列表中的密钥 (#{logKeyId})</option>
                  )}
                  {sortedTeamKeys.map((k) => (
                    <option key={k.id} value={k.id}>
                      {k.name} ({k.masked_key})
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
            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              <span className="text-[12px] text-[var(--text-tertiary)] font-mono-num">
                共 {teamLogTotal} 条调用记录 · {teamErrTotal} 条错误记录
              </span>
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
                    setLogKeyId('');
                    setLogModel('');
                    setLogEndpoint('');
                    setLogStream('all');
                    setLogRange('7d');
                    setLogPage(1);
                    setErrPage(1);
                  }}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RotateCcw className="w-3.5 h-3.5" />
                  重置
                </button>
              </div>
            </div>
          </div>

          <div className="g-card overflow-x-auto">
            <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold">
              团队调用明细
            </div>
            <table aria-label="团队调用明细" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                  <th scope="col" className="py-2 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2 px-4 font-medium">成员</th>
                  <th scope="col" className="py-2 px-4 font-medium">API 密钥</th>
                  <th scope="col" className="py-2 px-4 font-medium">模型 / 类型</th>
                  <th scope="col" className="py-2 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                  <th scope="col" className="py-2 px-4 font-medium text-right">TTFT / 耗时</th>
                  <th scope="col" className="py-2 px-4 font-medium text-right">实扣</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {usageError ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--sem-red)]">
                      加载团队调用记录失败：{usageErrObj instanceof Error ? usageErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchTeamUsage()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : usageLoading ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--text-secondary)]">
                      加载团队调用记录中…
                    </td>
                  </tr>
                ) : (usageRes?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--text-secondary)]">
                      未找到匹配的团队调用记录
                    </td>
                  </tr>
                ) : (
                  (usageRes?.items ?? []).map((it) => (
                    <tr key={it.id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-2 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={it.created_at} />
                      </td>
                      <td className="py-2 px-4 text-[12px]">
                        <div className="font-medium">{it.username || '—'}</div>
                        <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                          {it.user_email || '—'}
                        </div>
                      </td>
                      <td className="py-2 px-4 text-[12px] whitespace-nowrap">
                        {it.api_key_name ?? (it.api_key_id != null ? `#${it.api_key_id}` : '—')}
                      </td>
                      <td className="py-2 px-4 font-mono-num whitespace-nowrap">
                        <div className="inline-flex items-center gap-1.5">
                          <span>{it.model || '—'}</span>
                          <span className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                            {it.stream ? '流式' : '非流式'}
                          </span>
                        </div>
                      </td>
                      <td className="py-2 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                        {formatCompactNumber(it.input_tokens ?? 0)} /{' '}
                        <span className="text-[var(--sem-green)]">
                          {formatCompactNumber(it.cache_read_tokens ?? 0)}
                        </span>{' '}
                        / {formatCompactNumber(it.output_tokens ?? 0)}
                      </td>
                      <td className="py-2 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                        {formatDurationMs(it.first_token_ms)} / {formatDurationMs(it.duration_ms)}
                      </td>
                      <td className="py-2 px-4 font-mono-num text-right font-medium whitespace-nowrap">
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

          <div className="g-card overflow-x-auto">
            <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-baseline gap-2">
                <span>团队错误诊断</span>
                <span className="text-[11px] font-normal text-[var(--text-tertiary)]">
                  按上方「成员」与「时间范围」筛选
                </span>
              </div>
              <div className="flex items-center gap-2">
                <span className="text-[12px] font-normal font-mono-num text-[var(--text-secondary)]">
                  共 {teamErrTotal} 条
                </span>
                <button
                  type="button"
                  onClick={() => void refetchTeamErrors()}
                  className="g-btn-outline px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RefreshCw className={`w-3 h-3 ${errFetching ? 'animate-spin' : ''}`} />
                  刷新
                </button>
              </div>
            </div>
            <table aria-label="团队错误诊断" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">成员</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">状态与分类</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">诊断信息</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {errError ? (
                  <tr>
                    <td colSpan={4} className="py-6 text-center text-[var(--sem-red)]">
                      加载团队错误记录失败：{errErrObj instanceof Error ? errErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchTeamErrors()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : errLoading ? (
                  <tr>
                    <td colSpan={4} className="py-6 text-center text-[var(--text-secondary)]">
                      加载团队错误记录中…
                    </td>
                  </tr>
                ) : (errRes?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={4} className="py-6 text-center text-[var(--text-secondary)]">
                      无错误记录
                    </td>
                  </tr>
                ) : (
                  (errRes?.items ?? []).map((e) => (
                    <tr key={e.id}>
                      <td className="py-2 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={e.created_at} />
                      </td>
                      <td className="py-2 px-4 font-mono-num text-[12px]">{e.user_email || '—'}</td>
                      <td className="py-2 px-4 whitespace-nowrap">
                        <span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                          {e.status_code} · {e.category || 'error'}
                        </span>
                      </td>
                      <td className="py-2 px-4">{e.message || '—'}</td>
                    </tr>
                  ))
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
        </div>
      )}

      {tab === 'pools' && (
        <div className="flex flex-col gap-4">
          {poolsError ? (
            <div className="g-card p-8 flex flex-col items-center text-center gap-3">
              <div className="text-[15px] font-semibold text-[var(--text-primary)]">加载号池健康状态失败</div>
              <div className="text-[13px] text-[var(--text-secondary)]">
                {poolsErrObj instanceof Error ? poolsErrObj.message : '服务暂时不可达，请重试'}
              </div>
              <button
                type="button"
                onClick={() => void refetchPools()}
                className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
              >
                重试
              </button>
            </div>
          ) : poolsLoading ? (
            <div className="g-card p-8 text-center text-[13px] text-[var(--text-secondary)]">
              加载路由池健康水位中…
            </div>
          ) : (poolsRes?.pools ?? []).length === 0 ? (
            <div className="g-card">
              <EmptyState
                icon={<Server className="w-5 h-5" />}
                title="当前团队暂未分配可用路由池"
                description="请联系超级管理员在「团队与 TL 管理」中为本团队绑定默认路由分组并分配活跃 OpenAI 账号。"
              />
            </div>
          ) : (
            (poolsRes?.pools ?? []).map((pool) => (
              <div key={pool.group_id} className="g-card overflow-hidden">
                <div className="px-5 py-3 border-b border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2">
                  <div className="font-semibold text-[14px] flex items-center gap-2">
                    <Server className="w-4 h-4 text-[var(--brand-primary)]" />
                    {pool.group_name}
                  </div>
                  <span className="text-[12px] font-mono-num text-[var(--text-secondary)]">
                    倍率 {formatMultiplier(pool.rate_multiplier)} · {pool.nodes.length} 个匿名节点
                  </span>
                </div>
                {pool.nodes.length === 0 ? (
                  <div className="px-5 py-8 text-center text-[13px] text-[var(--text-secondary)]">
                    该路由池暂未分配活跃上游节点
                  </div>
                ) : (
                  <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3 p-4">
                    {pool.nodes.map((n) => (
                      <div key={n.alias} className="rounded-xl border border-[var(--border-hairline)] p-3 flex flex-col gap-2">
                        <div className="flex items-center justify-between gap-2">
                          <span className="font-mono-num font-semibold text-[13px]">{n.alias}</span>
                          <AccountStatusBadge status={n.runtime_status} />
                        </div>
                        <div className="text-[12px] font-mono-num text-[var(--text-secondary)] flex justify-between">
                          <span>5h: {n.usage_5h_percent != null ? `${n.usage_5h_percent.toFixed(0)}%` : '—'}</span>
                          <span>7d: {n.usage_7d_percent != null ? `${n.usage_7d_percent.toFixed(0)}%` : '—'}</span>
                          <span>
                            并发: {n.concurrency_active}/{n.concurrency_limit}
                          </span>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            ))
          )}
        </div>
      )}
    </div>
  );
}
