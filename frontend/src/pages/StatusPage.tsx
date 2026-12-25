import { useMemo, useState } from 'react';
import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { Activity, Clock, Cpu, RefreshCw, Sparkles, Zap } from 'lucide-react';
import { apiFetch, loadSnapshotWithMeta, saveSnapshot } from '../api/client';
import { KpiCard } from '../components/KpiCard';
import { PulseMatrix } from '../components/PulseMatrix';
import type { ChannelMonitorResponse } from '../types';
import { formatCompactNumber, formatDurationMs, formatPct } from '../utils/format';

const RANGES = ['3h', '12h', '24h', '3d'] as const;

export function StatusPage() {
  const [range, setRange] = useState<(typeof RANGES)[number]>('3h');
  const snapKey = `channel-monitor:${range}`;
  const snapMeta = useMemo(
    () => loadSnapshotWithMeta<ChannelMonitorResponse>(snapKey),
    [snapKey],
  );

  const { data, error, isFetching, refetch } = useQuery<ChannelMonitorResponse, Error>({
    queryKey: ['channel-monitor', range],
    queryFn: async () => {
      const res = await apiFetch<ChannelMonitorResponse>(
        `/api/v1/public/channel-monitor?range=${range}`,
        { skipAuth: true },
      );
      saveSnapshot(snapKey, res);
      return res;
    },
    initialData: snapMeta?.data,
    initialDataUpdatedAt: snapMeta?.ts,
    placeholderData: keepPreviousData,
    refetchInterval: 30_000,
    refetchIntervalInBackground: false,
  });

  const kpis = data?.kpis;
  const pricing = data?.pricing ?? [];
  const totalReqs = (kpis?.success_count ?? 0) + (kpis?.error_count ?? 0);
  const hasTraffic = totalReqs > 0;
  const isAvgTtft = data?.ttft_metric_kind === 'avg' || range === '3d';
  const ttftValue = isAvgTtft
    ? (kpis?.ttft_avg_ms ?? kpis?.ttft_p50_ms)
    : kpis?.ttft_p50_ms;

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
          <div className="inline-flex rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)]">
            {RANGES.map((r) => (
              <button
                key={r}
                type="button"
                onClick={() => setRange(r)}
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
            onClick={() => refetch()}
            className="g-btn-outline px-3.5 py-1.5 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${isFetching ? 'animate-spin' : ''}`} />
            刷新
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
        <KpiCard
          label={`${range} 综合成功率`}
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
          subtext={kpis ? `${formatCompactNumber(kpis.tpm)} TPM · ${kpis.tokens_per_sec.toFixed(0)} tok/s` : undefined}
          icon={<Cpu className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      <PulseMatrix data={data} error={error} isFetching={isFetching} onRetry={() => refetch()} />

      <div className="g-card overflow-hidden">
        <div className="px-5 py-3.5 border-b border-[var(--border-hairline)] flex items-center justify-between">
          <div className="flex items-center gap-2">
            <Sparkles className="w-4 h-4 text-[var(--brand-primary)]" />
            <h2 className="text-[15px] font-semibold">OpenAI 模型额度核算参考（USD / 1M Tokens）</h2>
          </div>
          <span className="text-[12px] text-[var(--text-tertiary)]">
            共 {pricing.length} 个核心模型 · 实际额度扣减按分组倍率与缓存命中计算
          </span>
        </div>
        <div className="overflow-x-auto">
          <table className="w-full text-left border-collapse">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-5 font-medium">模型 ID</th>
                <th className="py-2.5 px-4 font-medium text-right">输入 / 1M</th>
                <th className="py-2.5 px-4 font-medium text-right">缓存命中 / 1M</th>
                <th className="py-2.5 px-5 font-medium text-right">输出 / 1M</th>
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
