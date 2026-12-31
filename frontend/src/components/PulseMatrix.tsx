import { useEffect, useState } from 'react';
import { AlertTriangle, RefreshCw, ShieldAlert } from 'lucide-react';
import type { ChannelMonitorResponse, ChannelTimelineSlot } from '../types';
import { diagnosticToneBadgeClass, getErrorCategoryMeta } from '../utils/errorDiagnostics';
import {
  formatCompactNumber,
  formatDurationMs,
  formatExactTime,
  formatPct,
  pulseColorVar,
} from '../utils/format';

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

function describeSlot(slot: ChannelTimelineSlot): string {
  const tsLabel = slot.ts ? formatExactTime(slot.ts) : '未知时段';
  if (slot.state === 'empty') {
    return `${tsLabel} · 无流量`;
  }
  return `${tsLabel} · 请求 ${slot.requests}，失败 ${slot.errors}，可用率 ${formatPct(slot.success_rate, 1)}`;
}

export function PulseMatrix({ data, error, isFetching, onRetry }: PulseMatrixProps) {
  const [selectedModel, setSelectedModel] = useState<string | null>(null);
  const [selectedSlot, setSelectedSlot] = useState<{ model: string; slot: ChannelTimelineSlot } | null>(null);
  const viewState = deriveErrorViewState(Boolean(data), error);
  const isAvgTtft = data?.ttft_metric_kind === 'avg' || data?.range === '3d';

  // Reset slot/model selection when monitor window range changes (FE-12)
  useEffect(() => {
    setSelectedModel(null);
    setSelectedSlot(null);
  }, [data?.range]);

  // Synchronize selected slot with latest polled observation or clear if slot rotated out (FE-12)
  useEffect(() => {
    if (!data) return;
    setSelectedSlot((prev) => {
      if (!prev) return null;
      const modelItem = Array.isArray(data.models)
        ? data.models.find((m) => m.model === prev.model)
        : undefined;
      const fresh = Array.isArray(modelItem?.timeline)
        ? modelItem.timeline.find((s) => s.ts === prev.slot.ts)
        : undefined;
      if (!fresh) return null;
      if (fresh === prev.slot) return prev;
      return { model: prev.model, slot: fresh };
    });
  }, [data?.observed_at, data?.models]);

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

  const models = Array.isArray(data?.models) ? data!.models : [];
  const aggregatedErrors = (() => {
    const raw = Array.isArray(data?.errors) ? data!.errors.filter((e) => e.count > 0) : [];
    const byCat = new Map<string, { category: string; count: number; details: string[] }>();
    for (const item of raw) {
      const cur = byCat.get(item.category);
      const detail = `${item.model} (${item.status_code}): ${item.count}`;
      if (cur) {
        cur.count += item.count;
        cur.details.push(detail);
      } else {
        byCat.set(item.category, { category: item.category, count: item.count, details: [detail] });
      }
    }
    return Array.from(byCat.values()).sort((a, b) => b.count - a.count);
  })();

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
        <div className="min-w-[820px]">
          <div className="pulse-grid px-4 py-3 bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] font-medium text-[var(--text-secondary)]">
            <div>模型通道</div>
            <div className="text-right">可用率</div>
            <div className="text-right">{isAvgTtft ? '平均 TTFT' : 'P50 / P90 TTFT'}</div>
            <div className="text-right">缓存命中</div>
            <div className="text-right">请求数</div>
            <div className="text-right">RPM</div>
            <div className="flex items-center justify-between pl-2">
              <span>脉冲可用性矩阵</span>
              <span className="inline-flex items-center gap-1.5 normal-case tracking-normal text-[var(--text-secondary)]">
                <span
                  className="w-2.5 h-2.5 rounded-xs border border-[var(--border-strong)]"
                  style={{ background: 'var(--hc-empty)' }}
                />
                无流量
                <span className="w-2.5 h-2.5 rounded-xs ml-1" style={{ background: 'var(--hc-0)' }} />
                0%
                <span className="w-2.5 h-2.5 rounded-xs ml-1" style={{ background: 'var(--hc-10)' }} />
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
              const timeline = Array.isArray(m.timeline) ? m.timeline : [];
              const dense = timeline.length >= 36;
              const ttftText = (() => {
                if (!hasReqs) return '—';
                if (isAvgTtft) {
                  return formatDurationMs(m.ttft_avg_ms ?? m.ttft_p50_ms);
                }
                if (m.ttft_p50_ms === null && m.ttft_p90_ms === null) return '—';
                return `${formatDurationMs(m.ttft_p50_ms)} / ${formatDurationMs(m.ttft_p90_ms)}`;
              })();

              return (
                <div
                  key={m.model}
                  onClick={() => setSelectedModel(isSelected ? null : m.model)}
                  className={`pulse-grid px-4 py-3 border-b last:border-b-0 border-[var(--border-hairline)] cursor-pointer transition-colors ${
                    isSelected ? 'bg-[var(--brand-pill-bg)]/40' : 'hover:bg-[var(--bg-surface-hover)]'
                  }`}
                >
                  <div
                    title={m.model}
                    className="font-mono-num text-[13px] font-medium text-[var(--text-primary)] truncate"
                  >
                    {m.model}
                  </div>
                  <div
                    className={`font-mono-num text-right text-[13px] font-semibold ${successRateColorClass(m.success_rate, hasReqs)}`}
                  >
                    {hasReqs ? formatPct(m.success_rate, 1) : '—'}
                  </div>
                  <div className="font-mono-num text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                    {ttftText}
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
                  <div className={`flex items-center ${dense ? 'gap-[1px]' : 'gap-[2px]'} pl-2 h-6 min-w-[240px]`}>
                    {timeline.length === 0 ? (
                      <span className="text-[11px] text-[var(--text-tertiary)]">暂无时段明细</span>
                    ) : (
                      timeline.map((slot, idx) => {
                        const slotLabel = describeSlot(slot);
                        const isSlotSelected =
                          selectedSlot?.model === m.model && selectedSlot.slot.ts === slot.ts;
                        return (
                          <button
                            key={slot.ts || idx}
                            type="button"
                            aria-label={`${m.model} ${slotLabel}`}
                            title={slotLabel}
                            onClick={(e) => {
                              e.stopPropagation();
                              setSelectedModel(m.model);
                              setSelectedSlot(
                                isSlotSelected ? null : { model: m.model, slot },
                              );
                            }}
                            onFocus={() => setSelectedSlot({ model: m.model, slot })}
                            className={`flex-1 min-w-[3px] h-5 rounded-[3px] transition-transform duration-150 ease-out hover:scale-y-125 focus-visible:scale-y-125 cursor-pointer border-0 p-0 ${
                              isSlotSelected ? 'ring-1 ring-[var(--brand-primary)] scale-y-125' : ''
                            }`}
                            style={{ backgroundColor: pulseColorVar(slot.score, slot.state) }}
                          />
                        );
                      })
                    )}
                  </div>
                </div>
              );
            })
          )}
        </div>
      </div>

      {selectedSlot && (
        <div
          role="status"
          className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-[12px]"
        >
          <span className="font-mono-num text-[var(--text-primary)]">
            <strong>{selectedSlot.model}</strong> · {describeSlot(selectedSlot.slot)}
          </span>
          <button
            type="button"
            onClick={() => setSelectedSlot(null)}
            className="text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
          >
            收起
          </button>
        </div>
      )}

      {aggregatedErrors.length > 0 && (
        <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] px-4 py-2.5 flex flex-wrap items-center gap-2 text-[12px]">
          <span className="font-medium text-[var(--text-secondary)]">窗口内错误分类：</span>
          {aggregatedErrors.map((errItem) => {
            const catMeta = getErrorCategoryMeta(errItem.category);
            return (
              <span
                key={errItem.category}
                title={`${catMeta.label} (${errItem.category}) — ${errItem.details.join(' · ')}\n${catMeta.userHint}`}
                className={`inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[11px] ${diagnosticToneBadgeClass(catMeta.tone)}`}
              >
                <span className="font-medium">{catMeta.label}</span>
                <span className="font-mono-num opacity-75">{errItem.category}</span>
                <span className="font-mono-num font-semibold">
                  {formatCompactNumber(errItem.count)}
                </span>
              </span>
            );
          })}
        </div>
      )}
    </div>
  );
}
