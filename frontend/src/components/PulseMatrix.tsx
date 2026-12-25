import { useState } from 'react';
import { AlertTriangle, RefreshCw, ShieldAlert } from 'lucide-react';
import type { ChannelMonitorResponse } from '../types';
import { formatCompactNumber, formatDurationMs, formatPct, pulseColorVar } from '../utils/format';

export type ErrorViewState = 'ok' | 'stale' | 'empty_error';

interface PulseMatrixProps {
  data?: ChannelMonitorResponse;
  error?: Error | null;
  isFetching?: boolean;
  onRetry?: () => void;
}

export function deriveErrorViewState(hasData: boolean, error?: Error | null): ErrorViewState {
  if (!error) return 'ok';
  return hasData ? 'stale' : 'empty_error';
}

export function successRateColorClass(rate: number, hasReqs: boolean): string {
  if (!hasReqs) return 'text-[var(--text-tertiary)]';
  if (rate >= 0.99) return 'text-[var(--sem-green)]';
  if (rate >= 0.95) return 'text-[var(--sem-amber)]';
  return 'text-[var(--sem-red)]';
}

export function PulseMatrix({ data, error, isFetching, onRetry }: PulseMatrixProps) {
  const [selectedModel, setSelectedModel] = useState<string | null>(null);
  const viewState = deriveErrorViewState(Boolean(data), error);
  const isAvgTtft = data?.ttft_metric_kind === 'avg' || data?.range === '3d';

  if (viewState === 'empty_error') {
    return (
      <div className="g-card p-8 flex flex-col items-center justify-center text-center gap-3">
        <span className="w-11 h-11 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)] flex items-center justify-center">
          <ShieldAlert className="w-5 h-5" />
        </span>
        <div className="text-[15px] font-medium text-[var(--text-primary)]">
          暂时无法加载通道健康状态
        </div>
        <div className="text-[13px] text-[var(--text-secondary)] max-w-md">
          {error?.message || '服务暂时不可达，请稍后重试。'}
        </div>
        {onRetry && (
          <button
            type="button"
            onClick={onRetry}
            className="g-btn-tonal px-4 py-1.5 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${isFetching ? 'animate-spin' : ''}`} />
            重试
          </button>
        )}
      </div>
    );
  }

  const models = data?.models ?? [];

  return (
    <div className="flex flex-col gap-4">
      {viewState === 'stale' && (
        <div
          role="status"
          className="rounded-xl border border-[var(--sem-amber)] bg-[var(--sem-amber-bg)] px-4 py-2.5 text-[13px] text-[var(--sem-amber)] flex items-center justify-between gap-3"
        >
          <span className="inline-flex items-center gap-2">
            <AlertTriangle className="w-4 h-4 shrink-0" />
            最新轮询失败，当前展示最近一次成功快照（{error?.message}）
          </span>
          {onRetry && (
            <button
              type="button"
              onClick={onRetry}
              className="underline font-medium cursor-pointer shrink-0"
            >
              立即重试
            </button>
          )}
        </div>
      )}

      <div className="g-card overflow-x-auto">
        <div className="min-w-[760px]">
          <div className="pulse-grid px-4 py-2.5 border-b border-[var(--border-hairline)] text-[11px] font-medium uppercase tracking-wider text-[var(--text-tertiary)]">
            <div>模型通道</div>
            <div className="text-right">可用率</div>
            <div className="text-right">{isAvgTtft ? '平均 TTFT' : 'P50 / P90 TTFT'}</div>
            <div className="text-right">缓存命中</div>
            <div className="text-right">请求数</div>
            <div className="text-right">RPM</div>
            <div className="flex items-center justify-between pl-2">
              <span>脉冲可用性矩阵</span>
              <span className="inline-flex items-center gap-1 normal-case tracking-normal">
                <span className="w-2 h-2 rounded-xs" style={{ background: 'var(--hc-gap)' }} />
                空窗
                <span className="w-2 h-2 rounded-xs ml-1" style={{ background: 'var(--hc-empty)' }} />
                无流量
                <span className="w-2 h-2 rounded-xs ml-1" style={{ background: 'var(--hc-0)' }} />
                0%
                <span className="w-2 h-2 rounded-xs ml-1" style={{ background: 'var(--hc-10)' }} />
                100%
              </span>
            </div>
          </div>

          {models.length === 0 ? (
            <div className="px-4 py-10 text-center text-[13px] text-[var(--text-secondary)]">
              暂无通道监控数据
            </div>
          ) : (
            models.map((m) => {
              const isSelected = selectedModel === m.model;
              const hasReqs = m.requests > 0;
              return (
                <div
                  key={m.model}
                  onClick={() => setSelectedModel(isSelected ? null : m.model)}
                  className={`pulse-grid px-4 py-3 border-b last:border-b-0 border-[var(--border-hairline)] cursor-pointer transition-colors ${
                    isSelected ? 'bg-[var(--brand-pill-bg)]/40' : 'hover:bg-[var(--bg-surface-hover)]'
                  }`}
                >
                  <div className="font-mono-num text-[13px] font-medium text-[var(--text-primary)] truncate">
                    {m.model}
                  </div>
                  <div
                    className={`font-mono-num text-right text-[13px] font-semibold ${successRateColorClass(m.success_rate, hasReqs)}`}
                  >
                    {hasReqs ? formatPct(m.success_rate, 1) : '—'}
                  </div>
                  <div className="font-mono-num text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                    {hasReqs
                      ? isAvgTtft
                        ? formatDurationMs(m.ttft_avg_ms ?? m.ttft_p50_ms)
                        : `${formatDurationMs(m.ttft_p50_ms)} / ${formatDurationMs(m.ttft_p90_ms)}`
                      : '—'}
                  </div>
                  <div className="font-mono-num text-right text-[12px] text-[var(--text-secondary)]">
                    {hasReqs ? formatPct(m.cache_rate, 0) : '—'}
                  </div>
                  <div className="font-mono-num text-right text-[13px]">
                    {formatCompactNumber(m.requests)}
                  </div>
                  <div className="font-mono-num text-right text-[12px] text-[var(--text-secondary)]">
                    {hasReqs ? m.rpm.toFixed(1) : '0.0'}
                  </div>
                  <div className="flex items-center gap-[2px] pl-2 h-6">
                    {m.timeline.map((slot, idx) => (
                      <span
                        key={slot.ts || idx}
                        title={
                          slot.state === 'gap'
                            ? `${slot.ts}: 采集空窗 (gap)`
                            : slot.state === 'empty'
                              ? `${slot.ts}: 无流量`
                              : `${slot.ts}: ${slot.requests} reqs, err ${slot.errors} (${formatPct(slot.success_rate, 1)})`
                        }
                        className="flex-1 h-5 rounded-[2px] transition-transform hover:scale-y-125"
                        style={{ backgroundColor: pulseColorVar(slot.score, slot.state) }}
                      />
                    ))}
                  </div>
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
