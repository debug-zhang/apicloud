import { useId, useMemo, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Activity, AlertTriangle, Clock, DollarSign, KeyRound, Terminal, Zap } from 'lucide-react';
import { apiFetch, getStoredToken, saveMatchingAuthSnapshot } from '../api/client';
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
    avg_duration_ms: number | null;
  };
  total: {
    requests: number;
    total_tokens: number;
    actual_cost: string;
    lifetime_cost?: string;
    window_days?: number;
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

interface DailyPoint {
  date: string;
  shortDate: string;
  cost: number;
  requests: number;
}

function buildFilledDailySeries(
  rows: DashboardResponse['daily_usage'],
): DailyPoint[] {
  if (!rows || rows.length === 0) return [];
  const byDate = new Map<string, { cost: number; requests: number }>();
  for (const r of rows) {
    byDate.set(r.date, { cost: toNum(r.actual_cost), requests: r.requests });
  }
  const sortedDates = Array.from(byDate.keys()).sort();
  const start = new Date(`${sortedDates[0]}T00:00:00Z`);
  const end = new Date(`${sortedDates[sortedDates.length - 1]}T00:00:00Z`);
  if (Number.isNaN(start.getTime()) || Number.isNaN(end.getTime())) {
    return sortedDates.map((d) => {
      const entry = byDate.get(d)!;
      return { date: d, shortDate: d.slice(5), cost: entry.cost, requests: entry.requests };
    });
  }
  const points: DailyPoint[] = [];
  const cursor = new Date(start.getTime());
  let guard = 0;
  while (cursor.getTime() <= end.getTime() && guard < 35) {
    guard += 1;
    const iso = cursor.toISOString().slice(0, 10);
    const entry = byDate.get(iso) ?? { cost: 0, requests: 0 };
    points.push({
      date: iso,
      shortDate: iso.slice(5),
      cost: entry.cost,
      requests: entry.requests,
    });
    cursor.setUTCDate(cursor.getUTCDate() + 1);
  }
  return points;
}

function formatCompactUsdAxis(val: number): string {
  if (!Number.isFinite(val) || val <= 0) return '$0';
  if (val >= 1000) return `$${(val / 1000).toFixed(1)}k`;
  if (val >= 10) return `$${val.toFixed(0)}`;
  if (val >= 0.01) return `$${val.toFixed(2)}`;
  if (val >= 0.0001) return `$${val.toFixed(4)}`;
  return '<$0.0001';
}

function formatNextResetHint(kind: '1d' | '7d'): string {
  // Business timezone is Asia/Shanghai (UTC+8)
  const nowUtc = Date.now();
  const shMs = nowUtc + 8 * 3600 * 1000;
  const sh = new Date(shMs);
  const next = new Date(shMs);
  next.setUTCHours(24, 0, 0, 0);
  if (kind === '7d') {
    const day = sh.getUTCDay(); // 0=Sun..6=Sat
    const daysToNextMon = day === 0 ? 1 : 8 - day;
    next.setUTCDate(sh.getUTCDate() + daysToNextMon);
    next.setUTCHours(0, 0, 0, 0);
  }
  const diffMin = Math.max(1, Math.ceil((next.getTime() - shMs) / 60_000));
  const hours = Math.floor(diffMin / 60);
  const mins = diffMin % 60;
  if (hours >= 24) {
    const days = Math.floor(hours / 24);
    const remH = hours % 24;
    return `${days} 天 ${remH} 小时后重置`;
  }
  if (hours > 0) return `${hours} 小时 ${mins} 分钟后重置`;
  return `${mins} 分钟后重置`;
}

/**
 * Lightweight zero-dependency SVG area chart replacing Recharts 3 (saves ~426 KB bundle, R2-157/R2-168).
 */
function DailyCostChart({ data }: { data: DailyPoint[] }) {
  const [activeIdx, setActiveIdx] = useState<number | null>(null);
  const gradId = useId();
  const width = 640;
  const height = 180;
  const padL = 56;
  const padR = 16;
  const padT = 16;
  const padB = 28;
  const plotW = width - padL - padR;
  const plotH = height - padT - padB;

  const maxCost = useMemo(() => {
    const m = Math.max(...data.map((d) => d.cost), 0);
    return m > 0 ? m * 1.15 : 1;
  }, [data]);

  const coords = useMemo(() => {
    return data.map((d, i) => {
      const x =
        data.length === 1
          ? padL + plotW / 2
          : padL + (i / (data.length - 1)) * plotW;
      const safeCost = Math.max(0, Number.isFinite(d.cost) ? d.cost : 0);
      const y = padT + plotH - (safeCost / maxCost) * plotH;
      return { ...d, cost: safeCost, x, y };
    });
  }, [data, maxCost, plotH, plotW]);

  const linePath = useMemo(() => {
    if (coords.length === 0) return '';
    return coords.map((p, idx) => `${idx === 0 ? 'M' : 'L'} ${p.x.toFixed(1)} ${p.y.toFixed(1)}`).join(' ');
  }, [coords]);

  const areaPath = useMemo(() => {
    if (coords.length < 2) return '';
    const baseY = padT + plotH;
    return `${linePath} L ${coords[coords.length - 1].x.toFixed(1)} ${baseY} L ${coords[0].x.toFixed(1)} ${baseY} Z`;
  }, [coords, linePath, plotH]);

  const yTicks = [0, 0.5, 1];
  const xStep = Math.max(1, Math.ceil(coords.length / 6));
  const activePoint =
    (activeIdx !== null ? coords[activeIdx] : undefined) ?? coords[coords.length - 1];

  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-center justify-between text-[12px] text-[var(--text-secondary)] min-h-[20px]">
        {activePoint ? (
          <span className="font-mono-num">
            <strong>{activePoint.date}</strong> · 消耗{' '}
            <span className="text-[var(--brand-primary)] font-semibold">
              {formatUsd(activePoint.cost, activePoint.cost > 0 && activePoint.cost < 0.01 ? 4 : 2)}
            </span>{' '}
            · 请求 {formatCompactNumber(activePoint.requests)} 次
          </span>
        ) : (
          <span />
        )}
        <span className="text-[11px] text-[var(--text-tertiary)]">
          悬停或聚焦数据点查看详情
        </span>
      </div>

      <svg
        viewBox={`0 0 ${width} ${height}`}
        className="w-full h-44 overflow-visible"
        role="img"
        aria-label="近 30 日额度消耗趋势图"
        onMouseLeave={() => setActiveIdx(null)}
      >
        <defs>
          <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--brand-primary)" stopOpacity="0.28" />
            <stop offset="100%" stopColor="var(--brand-primary)" stopOpacity="0.02" />
          </linearGradient>
        </defs>
        {yTicks.map((t) => {
          const y = padT + plotH - t * plotH;
          return (
            <g key={t}>
              <line
                x1={padL}
                y1={y}
                x2={width - padR}
                y2={y}
                stroke="var(--border-hairline)"
                strokeDasharray="3 3"
              />
              <text
                x={padL - 8}
                y={y + 4}
                textAnchor="end"
                fontSize="11"
                fill="var(--text-tertiary)"
                className="font-mono-num"
              >
                {formatCompactUsdAxis(t * maxCost)}
              </text>
            </g>
          );
        })}

        {areaPath && (
          <path d={areaPath} fill={`url(#${gradId})`} />
        )}
        {coords.length >= 2 && (
          <path
            d={linePath}
            fill="none"
            stroke="var(--brand-primary)"
            strokeWidth={2.25}
            strokeLinejoin="round"
            strokeLinecap="round"
          />
        )}

        {coords.map((p, idx) => {
          const isSelected = activeIdx === idx;
          const showDot = coords.length === 1 || isSelected || p.cost > 0;
          const showLabel = idx === 0 || idx === coords.length - 1 || idx % xStep === 0;
          return (
            <g key={p.date}>
              {showLabel && (
                <text
                  x={p.x}
                  y={height - 6}
                  textAnchor="middle"
                  fontSize="11"
                  fill="var(--text-tertiary)"
                  className="font-mono-num"
                >
                  {p.shortDate}
                </text>
              )}
              {showDot && (
                <circle
                  cx={p.x}
                  cy={p.y}
                  r={isSelected || coords.length === 1 ? 4.5 : 2.5}
                  fill="var(--brand-primary)"
                  stroke="var(--bg-surface)"
                  strokeWidth={1.5}
                />
              )}
              <circle
                cx={p.x}
                cy={p.y}
                r={12}
                fill="transparent"
                tabIndex={0}
                role="button"
                aria-label={`${p.date}：消耗 ${formatUsd(p.cost, 4)}，请求 ${p.requests} 次`}
                onMouseEnter={() => setActiveIdx(idx)}
                onFocus={() => setActiveIdx(idx)}
                onBlur={() => setActiveIdx(null)}
                onClick={() => setActiveIdx(idx)}
                className="cursor-pointer outline-none"
              />
            </g>
          );
        })}
      </svg>
    </div>
  );
}

export function MemberDashboardPage({
  onOpenCodexGuide,
  onGoKeys,
  onGoOnboarding,
}: {
  onOpenCodexGuide: () => void;
  onGoKeys: () => void;
  onGoOnboarding?: () => void;
}) {
  const qc = useQueryClient();

  const { data, isLoading, isError, error, refetch } = useQuery<DashboardResponse>({
    queryKey: ['member-dashboard'],
    queryFn: async ({ signal }) => {
      const reqToken = getStoredToken();
      const res = await apiFetch<DashboardResponse>('/api/v1/me/dashboard', { signal });
      // Sync fresh profile ONLY if active session token has not changed while in-flight (FE-01)
      if (reqToken && getStoredToken() === reqToken && res?.profile) {
        saveMatchingAuthSnapshot(res.profile, reqToken);
        qc.setQueryData(['auth-me'], res.profile);
      }
      return res;
    },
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
          onClick={() => void refetch()}
          className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
        >
          重试
        </button>
      </div>
    );
  }

  if (isLoading || !data) {
    return <PageSkeleton variant="dashboard" cards={4} rows={4} />;
  }

  const { profile, today, total, daily_usage, model_stats } = data;
  const chartData = buildFilledDailySeries(daily_usage);

  const limit1d = parseLimit(profile.quota.limit_1d);
  const limit7d = parseLimit(profile.quota.limit_7d);
  const used1d = toNum(profile.quota.usage_1d);
  const used7d = toNum(profile.quota.usage_7d);
  const blocked1d = limit1d !== null && limit1d <= 0;
  const blocked7d = limit7d !== null && limit7d <= 0;
  const exhausted1d = limit1d !== null && limit1d > 0 && used1d >= limit1d;
  const exhausted7d = limit7d !== null && limit7d > 0 && used7d >= limit7d;
  const needsOnboarding =
    profile.role !== 'admin' && (!profile.team || profile.team.join_status !== 'active');

  const windowDays = total.window_days ?? 90;
  const lifetimeCostDisplay = total.lifetime_cost ?? total.actual_cost;
  const totalWindowLabel = total.lifetime_cost ? '全周期累计' : `近 ${windowDays} 日累计`;

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-[24px] font-semibold tracking-tight">你好，{profile.username}</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-1">
            {profile.team
              ? `当前团队：${profile.team.team_name}${
                  profile.team.join_status === 'pending'
                    ? '（入队待审批）'
                    : profile.team.team_role === 'tl'
                      ? '（团队 TL）'
                      : '（团队成员）'
                }`
              : profile.role === 'admin'
                ? '系统超级管理员'
                : '尚未加入团队'}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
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
            {needsOnboarding ? '完成入队以管理 Key' : '管理 API Key'}
          </button>
        </div>
      </div>

      {needsOnboarding && (
        <div
          role="status"
          className="rounded-xl border border-[var(--sem-amber)] bg-[var(--sem-amber-bg)] px-4 py-3 text-[13px] text-[var(--sem-amber)] flex flex-wrap items-center justify-between gap-3"
        >
          <span className="inline-flex items-center gap-2">
            <Clock className="w-4 h-4 shrink-0" />
            {profile.team?.join_status === 'pending'
              ? `您的「${profile.team.team_name}」入队申请正在等待管理员审批，审批通过后即可创建 API Key。`
              : '您尚未加入团队，加入团队后即可获得配额并创建 API Key。'}
          </span>
          {onGoOnboarding && (
            <button
              type="button"
              onClick={onGoOnboarding}
              className="g-btn-outline px-3 py-1 text-[12px] cursor-pointer shrink-0"
            >
              前往选择团队
            </button>
          )}
        </div>
      )}

      {(blocked1d || blocked7d || exhausted1d || exhausted7d) && (
        <div
          role="alert"
          className="rounded-xl border border-[var(--sem-red)]/40 bg-[var(--sem-red-bg)] px-4 py-3 text-[13px] text-[var(--sem-red)] flex items-start gap-2.5"
        >
          <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
          <div>
            {blocked1d || blocked7d ? (
              <span>
                您的个人配额上限已被设为 <strong>$0（已封禁）</strong>，当前 API 请求将返回 429 拒绝服务，请联系管理员调整配额。
              </span>
            ) : (
              <span>
                您的个人额度已耗尽，新请求将被限流（429）：
                {exhausted1d && ` 1d 日额度预计 ${formatNextResetHint('1d')}`}
                {exhausted1d && exhausted7d && '；'}
                {exhausted7d && ` 7d 周额度预计 ${formatNextResetHint('7d')}`}。
              </span>
            )}
          </div>
        </div>
      )}

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
        <KpiCard
          label="今日消耗额度"
          value={formatUsd(today.actual_cost)}
          subtext={`${totalWindowLabel} ${formatUsd(lifetimeCostDisplay)}`}
          icon={<DollarSign className="w-4 h-4" />}
          accent="blue"
        />
        <KpiCard
          label="今日请求次数"
          value={formatCompactNumber(today.requests)}
          subtext={`近 ${windowDays} 日累计 ${formatCompactNumber(total.requests)} 次`}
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
          subtext={`今日均值 ${today.requests > 0 ? formatDurationMs(today.avg_duration_ms) : '—'}`}
          icon={<Terminal className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-3 gap-4">
        <div className="g-card p-5 flex flex-col gap-3.5">
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-[15px] font-semibold">个人额度管控</h2>
            <span className="text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
              团队配额 · 无需充值
            </span>
          </div>
          <QuotaBar label="1d" used={used1d} limit={limit1d} />
          <QuotaBar label="7d" used={used7d} limit={limit7d} />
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
            <DailyCostChart data={chartData} />
          )}
        </div>
      </div>

      <div className="g-card overflow-hidden">
        <div className="px-5 py-3.5 border-b border-[var(--border-hairline)]">
          <h2 className="text-[15px] font-semibold">近 30 日模型调用分布</h2>
        </div>
        <div className="overflow-x-auto">
          <table aria-label="近 30 日模型调用分布" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                <th scope="col" className="py-2.5 px-5 font-medium">模型</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">请求数</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">总 Tokens</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">缓存命中</th>
                <th scope="col" className="py-2.5 px-5 font-medium text-right">实扣额度</th>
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
