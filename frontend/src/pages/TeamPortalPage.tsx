import { useQuery } from '@tanstack/react-query';
import { Activity, DollarSign, Eye, KeyRound, Server, Users } from 'lucide-react';
import { apiFetch } from '../api/client';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import { EmptyState } from '../components/EmptyState';
import { KpiCard } from '../components/KpiCard';
import { QuotaBar } from '../components/QuotaBar';
import type { ApiKeyItem } from '../types';
import {
  formatCompactNumber,
  formatDurationMs,
  formatRelativeTime,
  formatUsd,
  parseLimit,
  sortApiKeysByUsage,
  toNum,
} from '../utils/format';

export type TeamViewTab = 'overview' | 'members' | 'keys' | 'logs' | 'pools';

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
  const { data: overview, isLoading: overviewLoading } = useQuery<Record<string, unknown>>({
    queryKey: ['team-overview', teamId],
    queryFn: () => apiFetch(`/api/v1/team/${teamId}/overview`),
    enabled: tab === 'overview',
  });
  const { data: membersRes, isLoading: membersLoading } = useQuery<{ members: Array<Record<string, unknown>> }>({
    queryKey: ['team-members', teamId],
    queryFn: () => apiFetch(`/api/v1/team/${teamId}/members`),
    enabled: tab === 'members' || tab === 'overview',
  });
  const { data: keysRes, isLoading: keysLoading } = useQuery<{ keys: ApiKeyItem[] }>({
    queryKey: ['team-keys', teamId],
    queryFn: async () => {
      const r = await apiFetch<{ keys: ApiKeyItem[] }>(`/api/v1/team/${teamId}/keys`);
      return { keys: sortApiKeysByUsage(r.keys ?? []) };
    },
    enabled: tab === 'keys',
  });
  const { data: usageRes } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['team-usage', teamId],
    queryFn: () => apiFetch(`/api/v1/team/${teamId}/usage?page=1&page_size=50`),
    enabled: tab === 'logs',
  });
  const { data: errRes } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['team-errors', teamId],
    queryFn: () => apiFetch(`/api/v1/team/${teamId}/errors?page=1&page_size=30`),
    enabled: tab === 'logs',
  });
  const { data: poolsRes } = useQuery<{
    pools: Array<{
      group_id: number;
      group_name: string;
      rate_multiplier: string;
      nodes: Array<{
        alias: string;
        runtime_status: string;
        usage_5h_percent: number | null;
        usage_7d_percent: number | null;
        concurrency_active: number;
        concurrency_limit: number;
      }>;
    }>;
  }>({
    queryKey: ['team-pools', teamId],
    queryFn: () => apiFetch(`/api/v1/team/${teamId}/pools`),
    enabled: tab === 'pools' || tab === 'overview',
  });

  const TAB_TITLES: Record<typeof tab, string> = {
    overview: '团队总览',
    members: '团队成员',
    keys: '团队 Key',
    logs: '团队调用与错误',
    pools: '号池健康',
  };

  return (
    <div className="flex flex-col gap-5" data-testid="team-tl-readonly-view">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <h1 className="text-[22px] font-semibold tracking-tight">{TAB_TITLES[tab]}</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5 text-pretty">
            查看本团队全员额度、掩码 Key、调用诊断与号池健康水位（无跨团队数据、无写操作权限）
          </p>
        </div>
        <span className="inline-flex items-center gap-1.5 px-3 py-1 rounded-full text-[12px] font-medium bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] shrink-0 whitespace-nowrap">
          <Eye className="w-3.5 h-3.5" />
          团队 TL · 仅查看（只读）
        </span>
      </div>

      {tab === 'overview' && overviewLoading && !overview && (
        <div className="flex flex-col gap-5">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
            {[0, 1, 2, 3].map((idx) => (
              <div key={idx} className="g-card p-5 h-28 animate-pulse bg-[var(--bg-surface-alt)]/60" />
            ))}
          </div>
          <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
            <div className="g-card p-5 h-56 animate-pulse bg-[var(--bg-surface-alt)]/60" />
            <div className="g-card p-5 h-56 animate-pulse bg-[var(--bg-surface-alt)]/60" />
          </div>
        </div>
      )}

      {tab === 'overview' && overview && (
        <div className="flex flex-col gap-5">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
            <KpiCard
              label="团队活跃成员"
              value={String(overview.member_count ?? 0)}
              subtext={String((overview.team as Record<string, unknown>)?.name ?? '')}
              icon={<Users className="w-4 h-4" />}
              accent="blue"
            />
            <KpiCard
              label="24h 团队请求"
              value={formatCompactNumber(Number((overview.last_24h as Record<string, unknown>)?.requests ?? 0))}
              subtext={`错误 ${formatCompactNumber(Number((overview.last_24h as Record<string, unknown>)?.errors ?? 0))}`}
              icon={<Activity className="w-4 h-4" />}
              accent="green"
            />
            <KpiCard
              label="24h 总 Tokens"
              value={formatCompactNumber(Number((overview.last_24h as Record<string, unknown>)?.total_tokens ?? 0))}
              subtext={`真实 ${formatCompactNumber(Number((overview.last_24h as Record<string, unknown>)?.real_tokens ?? 0))}`}
              icon={<KeyRound className="w-4 h-4" />}
              accent="amber"
            />
            <KpiCard
              label="24h 实扣额度"
              value={formatUsd(String((overview.last_24h as Record<string, unknown>)?.actual_cost ?? '0'))}
              subtext="含倍率折算实扣"
              icon={<DollarSign className="w-4 h-4" />}
              accent="gray"
            />
          </div>

          <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
            <div className="g-card p-5 flex flex-col gap-3">
              <div className="flex items-center justify-between">
                <div className="text-[14px] font-semibold">团队成员 7d 额度消耗排行</div>
                <span className="text-[11px] text-[var(--text-tertiary)]">
                  共 {(membersRes?.members ?? []).length} 人
                </span>
              </div>
              {(membersRes?.members ?? []).length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">暂无团队成员数据</div>
              ) : (
                <div className="flex flex-col gap-2.5">
                  {[...(membersRes?.members ?? [])]
                    .sort((a, b) => toNum(b.usage_7d as string) - toNum(a.usage_7d as string))
                    .slice(0, 6)
                    .map((m) => (
                      <div key={String(m.user_id)} className="flex flex-col sm:flex-row sm:items-center justify-between gap-2 sm:gap-4 py-2 border-b border-[var(--border-hairline)] last:border-b-0">
                        <div className="min-w-0 flex-1">
                          <div className="text-[13px] font-medium truncate">{String(m.username ?? '')}</div>
                          <div className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate">{String(m.email ?? '')}</div>
                        </div>
                        <div className="w-full sm:w-64 shrink-0">
                          <QuotaBar compact label="7d" used={toNum(m.usage_7d as string)} limit={parseLimit(m.quota_limit_7d as string | null)} />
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
              {(poolsRes?.pools ?? []).length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-6 text-center">暂未分配可用路由池</div>
              ) : (
                <div className="flex flex-col gap-3">
                  {(poolsRes?.pools ?? []).map((p) => (
                    <div key={p.group_id} className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-3 flex flex-col gap-2">
                      <div className="flex items-center justify-between text-[13px]">
                        <span className="font-medium">{p.group_name}</span>
                        <span className="font-mono-num text-[11px] text-[var(--text-secondary)]">
                          {Number(p.rate_multiplier)}x · {p.nodes.length} 节点
                        </span>
                      </div>
                      <div className="flex flex-wrap gap-2">
                        {p.nodes.map((n) => (
                          <div key={n.alias} className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-hairline)] text-[11px]">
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
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">成员</th>
                <th className="py-2.5 px-4 font-medium">角色 / 状态</th>
                <th className="py-2.5 px-4 font-medium">Key 数 / 并发</th>
                <th className="py-2.5 px-4 font-medium min-w-[240px]">1d / 7d 消耗</th>
                <th className="py-2.5 px-4 font-medium text-right">最近活跃</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {membersLoading ? (
                <tr>
                  <td colSpan={5} className="py-10 text-center text-[var(--text-secondary)]">
                    加载团队成员中…
                  </td>
                </tr>
              ) : (membersRes?.members ?? []).length === 0 ? (
                <tr>
                  <td colSpan={5}>
                    <EmptyState icon={<Users className="w-5 h-5" />} title="暂无团队成员" description="目前该团队下还没有成员记录。" />
                  </td>
                </tr>
              ) : (
                (membersRes?.members ?? []).map((m) => {
                  const joinStatus = String(m.join_status ?? '');
                  const isPending = joinStatus === 'pending';
                  const statusLabel =
                    joinStatus === 'active'
                      ? '正常'
                      : joinStatus === 'pending'
                        ? '待审批'
                        : joinStatus === 'disabled'
                          ? '已停用'
                          : joinStatus;
                  return (
                    <tr key={String(m.user_id)} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-3 px-4">
                        <div className="font-medium">{String(m.username ?? '')}</div>
                        <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{String(m.email ?? '')}</div>
                      </td>
                      <td className="py-3 px-4 whitespace-nowrap">
                        <span className="px-2 py-0.5 rounded-full text-[11px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                          {m.team_role === 'tl' ? '团队 TL' : '成员'} · {statusLabel}
                        </span>
                      </td>
                      <td className="py-3 px-4 font-mono-num text-[12px] whitespace-nowrap">
                        {String(m.key_count ?? 0)} 个 Key · 并发 {String(m.concurrency_limit ?? 0)}
                      </td>
                      <td className="py-3 px-4">
                        {isPending ? (
                          <span className="inline-flex items-center px-2.5 py-0.5 rounded-full text-[11px] bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]">
                            待审批，审批后自动下发默认额度
                          </span>
                        ) : (
                          <div className="flex flex-col gap-1">
                            <QuotaBar compact label="1d" used={toNum(m.usage_1d as string)} limit={parseLimit(m.quota_limit_1d as string)} />
                            <QuotaBar compact label="7d" used={toNum(m.usage_7d as string)} limit={parseLimit(m.quota_limit_7d as string)} />
                          </div>
                        )}
                      </td>
                      <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        {formatRelativeTime(m.last_active_at ? String(m.last_active_at) : null)}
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
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">归属成员</th>
                <th className="py-2.5 px-4 font-medium">Key 名称与掩码</th>
                <th className="py-2.5 px-4 font-medium">路由池</th>
                <th className="py-2.5 px-4 font-medium min-w-[240px]">1d / 7d 消耗</th>
                <th className="py-2.5 px-4 font-medium text-right">最近使用</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {keysLoading ? (
                <tr>
                  <td colSpan={5} className="py-10 text-center text-[var(--text-secondary)]">
                    加载团队 Key 中…
                  </td>
                </tr>
              ) : (keysRes?.keys ?? []).length === 0 ? (
                <tr>
                  <td colSpan={5}>
                    <EmptyState icon={<KeyRound className="w-5 h-5" />} title="暂无团队 API Key" description="成员创建 API Key 后，其掩码与消耗水位将汇总展示于此。" />
                  </td>
                </tr>
              ) : (
                (keysRes?.keys ?? []).map((k) => (
                <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4">
                    <div className="font-medium">{k.username}</div>
                    <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{k.user_email}</div>
                  </td>
                  <td className="py-3 px-4">
                    <div className="font-medium">{k.name}</div>
                    <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{k.masked_key}</div>
                  </td>
                  <td className="py-3 px-4 text-[var(--text-secondary)]">{k.group_name}</td>
                  <td className="py-3 px-4">
                    <div className="flex flex-col gap-1">
                      <QuotaBar compact label="1d" used={toNum(k.usage_1d)} limit={parseLimit(k.rate_limit_1d)} />
                      <QuotaBar compact label="7d" used={toNum(k.usage_7d)} limit={parseLimit(k.rate_limit_7d)} />
                    </div>
                  </td>
                  <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)]">
                    {formatRelativeTime(k.last_used_at)}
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
          <div className="g-card overflow-x-auto">
            <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold">
              团队调用明细（最近 50 条）
            </div>
            <table className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                  <th className="py-2 px-4 font-medium">时间</th>
                  <th className="py-2 px-4 font-medium">成员</th>
                  <th className="py-2 px-4 font-medium">模型</th>
                  <th className="py-2 px-4 font-medium text-right">总 Tokens</th>
                  <th className="py-2 px-4 font-medium text-right">耗时</th>
                  <th className="py-2 px-4 font-medium text-right">实扣</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {(usageRes?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                      暂无团队调用记录
                    </td>
                  </tr>
                ) : (
                  (usageRes?.items ?? []).map((it) => (
                    <tr key={String(it.id)}>
                      <td className="py-2 px-4 text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(String(it.created_at ?? ''))}</td>
                      <td className="py-2 px-4 font-mono-num text-[12px]">{String(it.user_email ?? '')}</td>
                      <td className="py-2 px-4 font-mono-num">{String(it.model ?? '')}</td>
                      <td className="py-2 px-4 font-mono-num text-right">{formatCompactNumber(Number(it.total_tokens ?? 0))}</td>
                      <td className="py-2 px-4 font-mono-num text-right text-[12px]">{formatDurationMs(Number(it.duration_ms ?? 0))}</td>
                      <td className="py-2 px-4 font-mono-num text-right">{formatUsd(String(it.actual_cost ?? '0'), 4)}</td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>

          <div className="g-card overflow-x-auto">
            <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold">
              团队错误诊断（最近 30 条）
            </div>
            <table className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                  <th className="py-2.5 px-4 font-medium">时间</th>
                  <th className="py-2.5 px-4 font-medium">成员</th>
                  <th className="py-2.5 px-4 font-medium">状态与分类</th>
                  <th className="py-2.5 px-4 font-medium">诊断信息</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {(errRes?.items ?? []).length === 0 ? (
                  <tr><td colSpan={4} className="py-6 text-center text-[var(--text-secondary)]">无错误记录</td></tr>
                ) : (
                  (errRes?.items ?? []).map((e) => (
                    <tr key={String(e.id)}>
                      <td className="py-2 px-4 text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(String(e.created_at ?? ''))}</td>
                      <td className="py-2 px-4 font-mono-num text-[12px]">{String(e.user_email ?? '')}</td>
                      <td className="py-2 px-4"><span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">{String(e.status_code ?? '')} · {String(e.category ?? '')}</span></td>
                      <td className="py-2 px-4">{String(e.message ?? '')}</td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>
        </div>
      )}

      {tab === 'pools' && (
        <div className="flex flex-col gap-4">
          {(poolsRes?.pools ?? []).length === 0 ? (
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
                <div className="px-5 py-3 border-b border-[var(--border-hairline)] flex items-center justify-between">
                  <div className="font-semibold text-[14px] flex items-center gap-2">
                    <Server className="w-4 h-4 text-[var(--brand-primary)]" />
                    {pool.group_name}
                  </div>
                  <span className="text-[12px] font-mono-num text-[var(--text-secondary)]">
                    倍率 {Number(pool.rate_multiplier)}x · {pool.nodes.length} 个匿名节点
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
                        <div className="flex items-center justify-between">
                          <span className="font-mono-num font-semibold text-[13px]">{n.alias}</span>
                          <AccountStatusBadge status={n.runtime_status} />
                        </div>
                        <div className="text-[12px] font-mono-num text-[var(--text-secondary)] flex justify-between">
                          <span>5h: {n.usage_5h_percent != null ? `${n.usage_5h_percent.toFixed(0)}%` : '—'}</span>
                          <span>7d: {n.usage_7d_percent != null ? `${n.usage_7d_percent.toFixed(0)}%` : '—'}</span>
                          <span>并发: {n.concurrency_active}/{n.concurrency_limit}</span>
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
