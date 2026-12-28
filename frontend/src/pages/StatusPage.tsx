import { useEffect, useMemo, useRef, useState } from 'react';
import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { Activity, Clock, Cpu, EyeOff, RefreshCw, Sparkles, Zap } from 'lucide-react';
import {
  ApiError,
  apiFetch,
  loadSnapshotWithMeta,
  removeSnapshot,
  saveSnapshot,
} from '../api/client';
import { KpiCard } from '../components/KpiCard';
import { PulseMatrix } from '../components/PulseMatrix';
import type { ChannelMonitorResponse } from '../types';
import { formatCompactNumber, formatDurationMs, formatPct } from '../utils/format';

const RANGES = ['3h', '12h', '24h', '3d'] as const;
type MonitorRange = (typeof RANGES)[number];

function isValidMonitorSnapshot(v: unknown): v is ChannelMonitorResponse {
  if (!v || typeof v !== 'object') return false;
  const obj = v as Record<string, unknown>;
  return (
    typeof obj.range === 'string' &&
    Array.isArray(obj.models) &&
    Array.isArray(obj.pricing) &&
    typeof obj.kpis === 'object' &&
    obj.kpis !== null
  );
}

function readInitialRange(): MonitorRange {
  if (typeof window === 'undefined') return '3h';
  const r = new URLSearchParams(window.location.search).get('range');
  if (r && (RANGES as readonly string[]).includes(r)) {
    return r as MonitorRange;
  }
  return '3h';
}

const SNAPSHOT_MAX_AGE_MS = 120_000;
const SIBLING_TAB_REUSE_WINDOW_MS = 25_000;

export function StatusPage() {
  const [range, setRange] = useState<MonitorRange>(() => readInitialRange());
  const snapKey = `channel-monitor:${range}`;
  const snapMeta = useMemo(
    () => loadSnapshotWithMeta<ChannelMonitorResponse>(snapKey, SNAPSHOT_MAX_AGE_MS, isValidMonitorSnapshot),
    [snapKey],
  );
  const forceRefreshRef = useRef(false);
  const initialSnapTsRef = useRef<Record<string, number>>({});
  const lastOwnWriteTsRef = useRef<Record<string, number>>({});

  useEffect(() => {
    if (initialSnapTsRef.current[snapKey] === undefined) {
      initialSnapTsRef.current[snapKey] = snapMeta?.ts ?? 0;
    }
  }, [snapKey, snapMeta?.ts]);

  useEffect(() => {
    if (typeof window === 'undefined') return;
    const onPopState = () => {
      setRange(readInitialRange());
    };
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  const handleSelectRange = (next: MonitorRange) => {
    setRange(next);
    if (typeof window !== 'undefined') {
      const params = new URLSearchParams(window.location.search);
      if (next === '3h') params.delete('range');
      else params.set('range', next);
      const qs = params.toString();
      const target = `${window.location.pathname}${qs ? `?${qs}` : ''}`;
      window.history.replaceState(null, '', target);
    }
  };

  const { data, error, isFetching, refetch } = useQuery<ChannelMonitorResponse, Error>({
    queryKey: ['channel-monitor', range],
    queryFn: async ({ signal }) => {
      const force = forceRefreshRef.current;
      forceRefreshRef.current = false;
      if (initialSnapTsRef.current[snapKey] === undefined) {
        initialSnapTsRef.current[snapKey] = snapMeta?.ts ?? 0;
      }
      // On 30s background polls, reuse a sibling tab's fresh (<25s) localStorage snapshot to avoid redundant requests (FE-11)
      if (!force) {
        const freshSnap = loadSnapshotWithMeta<ChannelMonitorResponse>(
          snapKey,
          SNAPSHOT_MAX_AGE_MS,
          isValidMonitorSnapshot,
        );
        const baselineTs = Math.max(
          initialSnapTsRef.current[snapKey] ?? 0,
          lastOwnWriteTsRef.current[snapKey] ?? 0,
        );
        if (
          freshSnap &&
          freshSnap.ts > baselineTs &&
          Date.now() - freshSnap.ts < SIBLING_TAB_REUSE_WINDOW_MS
        ) {
          lastOwnWriteTsRef.current[snapKey] = freshSnap.ts;
          return freshSnap.data;
        }
      }
      const res = await apiFetch<ChannelMonitorResponse>(
        `/api/v1/public/channel-monitor?range=${range}`,
        { skipAuth: true, signal },
      );
      if (!signal?.aborted) {
        lastOwnWriteTsRef.current[snapKey] = saveSnapshot(snapKey, res);
      }
      return res;
    },
    initialData: snapMeta?.data,
    initialDataUpdatedAt: snapMeta?.ts,
    placeholderData: (prev, prevQuery) => {
      // Do not keep stale data if public status was explicitly disabled
      if (prevQuery?.state.error instanceof ApiError && prevQuery.state.error.code === 'PUBLIC_STATUS_DISABLED') {
        return undefined;
      }
      return keepPreviousData(prev);
    },
    refetchInterval: (query) => {
      const err = query.state.error;
      if (err instanceof ApiError && err.status === 403 && err.code === 'PUBLIC_STATUS_DISABLED') {
        return false;
      }
      return 30_000;
    },
    refetchIntervalInBackground: false,
  });

  const handleManualRefresh = () => {
    forceRefreshRef.current = true;
    void refetch();
  };

  const isPublicDisabled =
    error instanceof ApiError &&
    error.status === 403 &&
    error.code === 'PUBLIC_STATUS_DISABLED';

  useEffect(() => {
    if (!isPublicDisabled) return;
    for (const r of RANGES) {
      removeSnapshot(`channel-monitor:${r}`);
    }
  }, [isPublicDisabled]);

  if (isPublicDisabled) {
    return (
      <div className="g-card p-10 max-w-lg mx-auto mt-10 flex flex-col items-center text-center gap-3">
        <span className="w-12 h-12 rounded-full bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] flex items-center justify-center">
          <EyeOff className="w-5 h-5" />
        </span>
        <h1 className="text-[18px] font-semibold text-[var(--text-primary)]">
          公共通道状态监控已关闭
        </h1>
        <p className="text-[13px] text-[var(--text-secondary)]">
          管理员已关闭未登录公开状态页访问，请登录后使用个人工作台或联系管理员了解详情。
        </p>
        <button
          type="button"
          onClick={handleManualRefresh}
          className="g-btn-outline px-4 py-1.5 text-[13px] mt-1 inline-flex items-center gap-1.5 cursor-pointer"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${isFetching ? 'animate-spin' : ''}`} />
          重新检查
        </button>
      </div>
    );
  }

  const effectiveRange = data?.range ?? range;
  const kpis = data?.kpis;
  const pricing = Array.isArray(data?.pricing) ? data!.pricing : [];
  const totalReqs = (kpis?.success_count ?? 0) + (kpis?.error_count ?? 0);
  const hasTraffic = totalReqs > 0;
  const isAvgTtft = data?.ttft_metric_kind === 'avg' || effectiveRange === '3d';
  const ttftValue = isAvgTtft
    ? (kpis?.ttft_avg_ms ?? kpis?.ttft_p50_ms ?? null)
    : (kpis?.ttft_p50_ms ?? null);

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight text-[var(--text-primary)]">
            通道状态监控
          </h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            每 30 秒自动刷新（后台标签页暂停），实时展示各模型通道健康状态矩阵与额度核算参考
          </p>
        </div>
        <div className="flex items-center gap-2">
          <div
            role="group"
            aria-label="选择监控时间范围"
            className="inline-flex rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)]"
          >
            {RANGES.map((r) => (
              <button
                key={r}
                type="button"
                aria-pressed={range === r}
                onClick={() => handleSelectRange(r)}
                className={`px-3 py-1 rounded-full text-[12px] font-medium cursor-pointer transition-colors ${
                  range === r
                    ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                    : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                {r}
              </button>
            ))}
          </div>
          <button
            type="button"
            onClick={handleManualRefresh}
            className="g-btn-outline px-3.5 py-1.5 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${isFetching ? 'animate-spin' : ''}`} />
            刷新
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
        <KpiCard
          label={`${effectiveRange} 综合成功率`}
          value={hasTraffic ? formatPct(kpis?.success_rate, 2) : '—'}
          subtext={
            hasTraffic && kpis
              ? `成功 ${formatCompactNumber(kpis.success_count)} / 错误 ${formatCompactNumber(kpis.error_count)}`
              : '当前窗口内暂无流量'
          }
          icon={<Activity className="w-4 h-4" />}
          accent={hasTraffic ? 'green' : 'gray'}
        />
        <KpiCard
          label={isAvgTtft ? '平均首字延迟 (TTFT)' : 'P50 首字延迟 (TTFT)'}
          value={hasTraffic ? formatDurationMs(ttftValue) : '—'}
          subtext={hasTraffic ? (isAvgTtft ? '小时级聚合平均首包' : '实时流式响应首包') : '等待请求样本'}
          icon={<Clock className="w-4 h-4" />}
          accent={hasTraffic ? 'blue' : 'gray'}
        />
        <KpiCard
          label="Prompt 缓存命中率"
          value={hasTraffic ? formatPct(kpis?.cache_rate, 1) : '—'}
          subtext={
            hasTraffic && kpis
              ? `命中 ${formatCompactNumber(kpis.cache_read_tokens)} tokens`
              : '暂无缓存统计'
          }
          icon={<Zap className="w-4 h-4" />}
          accent={hasTraffic ? 'amber' : 'gray'}
        />
        <KpiCard
          label="吞吐量 (RPM / TPM)"
          value={kpis ? kpis.rpm.toFixed(1) : '—'}
          unit={kpis ? 'RPM' : undefined}
          subtext={
            kpis
              ? `${formatCompactNumber(kpis.tpm)} TPM · ${kpis.tokens_per_sec.toFixed(0)} tok/s`
              : undefined
          }
          icon={<Cpu className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      <PulseMatrix data={data} error={error} isFetching={isFetching} onRetry={handleManualRefresh} />

      <div className="g-card overflow-hidden">
        <div className="px-5 py-3.5 border-b border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Sparkles className="w-4 h-4 text-[var(--brand-primary)]" />
            <h2 className="text-[15px] font-semibold">OpenAI 模型额度核算参考（USD / 1M Tokens）</h2>
          </div>
          <span className="text-[12px] text-[var(--text-tertiary)]">
            共 {pricing.length} 个核心模型 · 实际额度扣减按分组倍率与缓存命中计算
          </span>
        </div>
        <div className="overflow-x-auto">
          <table aria-label="OpenAI 模型额度核算参考" className="w-full text-left border-collapse">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-5 font-medium">模型 ID</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">输入 / 1M</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">缓存命中 / 1M</th>
                <th scope="col" className="py-2.5 px-5 font-medium text-right">输出 / 1M</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)] text-[13px]">
              {pricing.length === 0 ? (
                <tr>
                  <td colSpan={4} className="py-8 text-center text-[var(--text-secondary)]">
                    暂无模型目录
                  </td>
                </tr>
              ) : (
                pricing.map((m) => (
                  <tr key={m.model} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-5 font-mono-num font-medium text-[var(--text-primary)]">
                      {m.model}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right">
                      ${m.input_per_1m.toFixed(3)}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[var(--sem-green)]">
                      ${m.cache_read_per_1m.toFixed(3)}
                    </td>
                    <td className="py-2.5 px-5 font-mono-num text-right">
                      ${m.output_per_1m.toFixed(3)}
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
