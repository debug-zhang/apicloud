import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { apiFetch } from '../api/client';
import { formatCompactNumber, formatDurationMs, formatRelativeTime, formatUsd } from '../utils/format';

export function MemberUsageErrorsPage() {
  const [tab, setTab] = useState<'usage' | 'errors'>('usage');

  const { data: usageData, isLoading: loadingUsage } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['member-usage'],
    queryFn: () => apiFetch('/api/v1/me/usage?page=1&page_size=50'),
    enabled: tab === 'usage',
  });

  const { data: errData, isLoading: loadingErr } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['member-errors'],
    queryFn: () => apiFetch('/api/v1/me/errors?page=1&page_size=50'),
    enabled: tab === 'errors',
  });

  return (
    <div className="flex flex-col gap-5">
      <div className="flex items-center justify-between gap-3">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">调用明细与错误诊断</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            查看您名下 API Key 的实时调用记录、Token 缓存命中与安全错误诊断
          </p>
        </div>
        <div className="inline-flex rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)]">
          <button
            type="button"
            onClick={() => setTab('usage')}
            className={`px-4 py-1.5 rounded-full text-[13px] font-medium cursor-pointer ${
              tab === 'usage' ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)]' : 'text-[var(--text-secondary)]'
            }`}
          >
            调用明细
          </button>
          <button
            type="button"
            onClick={() => setTab('errors')}
            className={`px-4 py-1.5 rounded-full text-[13px] font-medium cursor-pointer ${
              tab === 'errors' ? 'bg-[var(--bg-surface)] text-[var(--sem-red)]' : 'text-[var(--text-secondary)]'
            }`}
          >
            错误诊断
          </button>
        </div>
      </div>

      {tab === 'usage' ? (
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">模型</th>
                <th className="py-2.5 px-4 font-medium">端点</th>
                <th className="py-2.5 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                <th className="py-2.5 px-4 font-medium text-right">TTFT / 耗时</th>
                <th className="py-2.5 px-4 font-medium text-right">实扣额度</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {loadingUsage ? (
                <tr><td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">加载中…</td></tr>
              ) : (usageData?.items ?? []).length === 0 ? (
                <tr><td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">暂无调用记录</td></tr>
              ) : (
                (usageData?.items ?? []).map((item) => (
                  <tr key={String(item.id)} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)]">
                      {formatRelativeTime(String(item.created_at ?? ''))}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num font-medium">{String(item.model ?? '')}</td>
                    <td className="py-2.5 px-4 font-mono-num text-[12px] text-[var(--text-secondary)]">
                      {String(item.endpoint ?? '')}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[12px]">
                      {formatCompactNumber(Number(item.input_tokens ?? 0))} /{' '}
                      <span className="text-[var(--sem-green)]">
                        {formatCompactNumber(Number(item.cache_read_tokens ?? 0))}
                      </span>{' '}
                      / {formatCompactNumber(Number(item.output_tokens ?? 0))}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[12px] text-[var(--text-secondary)]">
                      {formatDurationMs(item.first_token_ms ? Number(item.first_token_ms) : null)} /{' '}
                      {formatDurationMs(Number(item.duration_ms ?? 0))}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right font-medium">
                      {formatUsd(String(item.actual_cost ?? '0'), 4)}
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      ) : (
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">状态码 / 分类</th>
                <th className="py-2.5 px-4 font-medium">模型 / 端点</th>
                <th className="py-2.5 px-4 font-medium">安全诊断信息</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {loadingErr ? (
                <tr><td colSpan={4} className="py-8 text-center text-[var(--text-secondary)]">加载中…</td></tr>
              ) : (errData?.items ?? []).length === 0 ? (
                <tr><td colSpan={4} className="py-8 text-center text-[var(--text-secondary)]">近期无错误记录</td></tr>
              ) : (
                (errData?.items ?? []).map((item) => (
                  <tr key={String(item.id)} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                      {formatRelativeTime(String(item.created_at ?? ''))}
                    </td>
                    <td className="py-2.5 px-4 whitespace-nowrap">
                      <span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                        {String(item.status_code ?? '')} · {String(item.category ?? '')}
                      </span>
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-[12px] text-[var(--text-secondary)]">
                      {String(item.model ?? '—')} · {String(item.endpoint ?? '')}
                    </td>
                    <td className="py-2.5 px-4 text-[var(--text-primary)]">{String(item.message ?? '')}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
