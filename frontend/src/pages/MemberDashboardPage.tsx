import { useQuery } from '@tanstack/react-query';
import { Activity, DollarSign, KeyRound, Terminal, Zap } from 'lucide-react';
import {
  Area,
  AreaChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts';
import { apiFetch, getStoredToken } from '../api/client';
import { KpiCard } from '../components/KpiCard';
import { PageSkeleton } from '../components/PageSkeleton';
import { QuotaBar } from '../components/QuotaBar';
import type { UserProfile } from '../types';
import { formatCompactNumber, formatDurationMs, formatUsd, parseLimit, toNum } from '../utils/format';

interface DashboardResponse {
  profile: UserProfile;
  today: {
    requests: number;
    total_tokens: number;
    cache_read_tokens: number;
    actual_cost: string;
    avg_duration_ms: number;
  };
  total: {
    requests: number;
    total_tokens: number;
    actual_cost: string;
  };
  daily_usage: Array<{
    date: string;
    requests: number;
    total_tokens: number;
    actual_cost: string;
  }>;
  model_stats: Array<{
    model: string;
    requests: number;
    total_tokens: number;
    cache_read_tokens: number;
    actual_cost: string;
  }>;
}

export function MemberDashboardPage({
  onOpenCodexGuide,
  onGoKeys,
}: {
  onOpenCodexGuide: () => void;
  onGoKeys: () => void;
}) {
  const { data, isLoading, isError, error, refetch } = useQuery<DashboardResponse>({
    queryKey: ['member-dashboard'],
    queryFn: () => apiFetch<DashboardResponse>('/api/v1/me/dashboard'),
    enabled: Boolean(getStoredToken()),
    refetchInterval: () => (getStoredToken() ? 60_000 : false),
    refetchIntervalInBackground: false,
  });

  if (isError && !data) {
    return (
      <div className="g-card p-8 flex flex-col items-center text-center gap-3">
        <div className="text-[15px] font-semibold text-[var(--text-primary)]">加载个人概览失败</div>
        <div className="text-[13px] text-[var(--text-secondary)]">
          {error instanceof Error ? error.message : '服务暂时不可达，请稍后重试'}
        </div>
        <button
          type="button"
          onClick={() => refetch()}
          className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
        >
          重试
        </button>
      </div>
    );
  }

  if (isLoading || !data) {
    return <PageSkeleton cards={4} rows={4} />;
  }

  const { profile, today, total, daily_usage, model_stats } = data;
  const chartData = [...daily_usage]
    .reverse()
    .map((d) => ({ date: d.date.slice(5), cost: toNum(d.actual_cost), requests: d.requests }));

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">你好，{profile.username}</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            {profile.team
              ? `当前团队：${profile.team.team_name}（${profile.team.team_role === 'tl' ? '团队 TL · 只读超管视图已开启' : '团队成员'}）`
              : profile.role === 'admin'
                ? '系统超级管理员'
                : '尚未加入团队'}
          </p>
        </div>
        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={onOpenCodexGuide}
            className="g-btn-tonal px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <Terminal className="w-4 h-4" />
            Codex / SDK 接入配置
          </button>
          <button
            type="button"
            onClick={onGoKeys}
            className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <KeyRound className="w-4 h-4" />
            管理 API Key
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
        <KpiCard
          label="今日消耗额度"
          value={formatUsd(today.actual_cost)}
          subtext={`累计 ${formatUsd(total.actual_cost)}`}
          icon={<DollarSign className="w-4 h-4" />}
          accent="blue"
        />
        <KpiCard
          label="今日请求次数"
          value={formatCompactNumber(today.requests)}
          subtext={`累计 ${formatCompactNumber(total.requests)} 次`}
          icon={<Activity className="w-4 h-4" />}
          accent="green"
        />
        <KpiCard
          label="今日总 Tokens"
          value={formatCompactNumber(today.total_tokens)}
          subtext={`缓存命中 ${formatCompactNumber(today.cache_read_tokens)}`}
          icon={<Zap className="w-4 h-4" />}
          accent="amber"
        />
        <KpiCard
          label="并发上限 / 平均耗时"
          value={String(profile.concurrency_limit)}
          unit="并发"
          subtext={`今日均值 ${formatDurationMs(today.avg_duration_ms)}`}
          icon={<Terminal className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-3 gap-4">
        <div className="g-card p-5 flex flex-col gap-3.5">
          <div className="flex items-center justify-between">
            <h2 className="text-[15px] font-semibold">个人额度管控</h2>
            <span className="text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
              团队配额 · 无需充值
            </span>
          </div>
          <QuotaBar label="1d" used={toNum(profile.quota.usage_1d)} limit={parseLimit(profile.quota.limit_1d)} />
          <QuotaBar label="7d" used={toNum(profile.quota.usage_7d)} limit={parseLimit(profile.quota.limit_7d)} />
          <p className="text-[12px] text-[var(--text-tertiary)] pt-1 border-t border-[var(--border-hairline)]">
            1d 按自然日（00:00–23:59）统计，7d 按自然周（周一 00:00–周日 23:59）统计；名下所有 API Key 共享用户维度总额度。
          </p>
        </div>

        <div className="g-card p-5 lg:col-span-2 flex flex-col gap-3">
          <h2 className="text-[15px] font-semibold">近 30 日额度消耗趋势（USD）</h2>
          {chartData.length === 0 ? (
            <div className="h-44 flex items-center justify-center text-[13px] text-[var(--text-secondary)]">
              暂无历史调用趋势
            </div>
          ) : (
            <div className="h-44 w-full">
              <ResponsiveContainer width="100%" height="100%">
                <AreaChart data={chartData}>
                  <CartesianGrid strokeDasharray="3 3" stroke="var(--border-hairline)" />
                  <XAxis dataKey="date" tick={{ fontSize: 11, fill: 'var(--text-tertiary)' }} />
                  <YAxis tick={{ fontSize: 11, fill: 'var(--text-tertiary)' }} width={46} />
                  <Tooltip
                    contentStyle={{
                      background: 'var(--bg-surface)',
                      border: '1px solid var(--border-hairline)',
                      borderRadius: 10,
                      fontSize: 12,
                    }}
                  />
                  <Area
                    type="monotone"
                    dataKey="cost"
                    stroke="var(--brand-primary)"
                    fill="var(--brand-pill-bg)"
                    strokeWidth={2}
                  />
                </AreaChart>
              </ResponsiveContainer>
            </div>
          )}
        </div>
      </div>

      <div className="g-card overflow-hidden">
        <div className="px-5 py-3.5 border-b border-[var(--border-hairline)]">
          <h2 className="text-[15px] font-semibold">近 30 日模型调用分布</h2>
        </div>
        <div className="overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-5 font-medium">模型</th>
                <th className="py-2.5 px-4 font-medium text-right">请求数</th>
                <th className="py-2.5 px-4 font-medium text-right">总 Tokens</th>
                <th className="py-2.5 px-4 font-medium text-right">缓存命中</th>
                <th className="py-2.5 px-5 font-medium text-right">实扣额度</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {model_stats.length === 0 ? (
                <tr>
                  <td colSpan={5} className="py-8 text-center text-[var(--text-secondary)]">
                    暂无模型调用记录
                  </td>
                </tr>
              ) : (
                model_stats.map((m) => (
                  <tr key={m.model} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-5 font-mono-num font-medium">{m.model}</td>
                    <td className="py-2.5 px-4 font-mono-num text-right">{formatCompactNumber(m.requests)}</td>
                    <td className="py-2.5 px-4 font-mono-num text-right">{formatCompactNumber(m.total_tokens)}</td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[var(--sem-green)]">
                      {formatCompactNumber(m.cache_read_tokens)}
                    </td>
                    <td className="py-2.5 px-5 font-mono-num text-right font-medium">
                      {formatUsd(m.actual_cost)}
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
