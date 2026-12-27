import { useEffect, useState } from 'react';
import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { ChevronLeft, ChevronRight, RefreshCw, RotateCcw } from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { RelativeTime } from '../components/RelativeTime';
import type { ApiKeyItem, ErrorLogItem, UsageLogItem } from '../types';
import { formatCompactNumber, formatDurationMs, formatUsd } from '../utils/format';

const PAGE_SIZE = 30;
const ERR_PAGE_SIZE = 30;

function readInitialQuery() {
  if (typeof window === 'undefined') {
    return { tab: 'usage' as const, range: '7d' as const, page: 1, errPage: 1 };
  }
  const p = new URLSearchParams(window.location.search);
  const tab = p.get('tab') === 'errors' ? ('errors' as const) : ('usage' as const);
  const rawRange = p.get('range');
  const range =
    rawRange === 'all' || rawRange === '24h' || rawRange === '7d' || rawRange === '30d'
      ? rawRange
      : ('7d' as const);
  const rawPage = Number(p.get('page'));
  const page = Number.isInteger(rawPage) && rawPage > 0 ? rawPage : 1;
  const rawErrPage = Number(p.get('err_page'));
  const errPage = Number.isInteger(rawErrPage) && rawErrPage > 0 ? rawErrPage : 1;
  return { tab, range, page, errPage };
}

export function MemberUsageErrorsPage() {
  const [init] = useState(() => readInitialQuery());
  const [tab, setTab] = useState<'usage' | 'errors'>(init.tab);

  // Filter states for usage tab
  const [apiKeyId, setApiKeyId] = useState('');
  const [model, setModel] = useState('');
  const [endpoint, setEndpoint] = useState('');
  const [stream, setStream] = useState<'all' | 'true' | 'false'>('all');
  const [range, setRange] = useState<'all' | '24h' | '7d' | '30d'>(init.range);
  const [page, setPage] = useState(init.page);
  const [errPage, setErrPage] = useState(init.errPage);
  const [cachedModels, setCachedModels] = useState<string[]>([]);
  const [cachedEndpoints, setCachedEndpoints] = useState<string[]>([]);

  useEffect(() => {
    if (typeof window === 'undefined') return;
    const p = new URLSearchParams();
    if (tab === 'errors') {
      p.set('tab', 'errors');
      if (errPage > 1) p.set('err_page', String(errPage));
    } else {
      if (range !== '7d') p.set('range', range);
      if (page > 1) p.set('page', String(page));
    }
    const qs = p.toString();
    window.history.replaceState(null, '', `${window.location.pathname}${qs ? `?${qs}` : ''}`);
  }, [tab, range, page, errPage]);

  const hasToken = Boolean(getStoredToken());

  const { data: myKeys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['member-keys'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys', { signal })).keys ?? [],
    enabled: hasToken && tab === 'usage',
  });

  const buildUsageParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(page));
    p.set('page_size', String(PAGE_SIZE));
    p.set('range', range);
    if (apiKeyId) p.set('api_key_id', apiKeyId);
    if (model.trim()) p.set('model', model.trim());
    if (endpoint.trim()) p.set('endpoint', endpoint.trim());
    if (stream !== 'all') p.set('stream', stream);
    return p.toString();
  };

  const {
    data: usageData,
    isLoading: loadingUsage,
    isFetching: fetchingUsage,
    isPlaceholderData: usagePlaceholder,
    isError: usageError,
    error: usageErrObj,
    refetch: refetchUsage,
  } = useQuery<{
    items: UsageLogItem[];
    total?: number;
    filter_options?: { models?: string[]; endpoints?: string[] };
  }>({
    queryKey: ['member-usage', page, range, apiKeyId, model, endpoint, stream],
    queryFn: ({ signal }) => apiFetch(`/api/v1/me/usage?${buildUsageParams()}`, { signal }),
    enabled: hasToken && tab === 'usage',
    placeholderData: keepPreviousData,
  });

  useEffect(() => {
    if (usageData?.filter_options?.models) setCachedModels(usageData.filter_options.models);
    if (usageData?.filter_options?.endpoints) setCachedEndpoints(usageData.filter_options.endpoints);
  }, [usageData?.filter_options]);

  const rawModelOptions = usageData?.filter_options?.models ?? cachedModels;
  const rawEndpointOptions = usageData?.filter_options?.endpoints ?? cachedEndpoints;
  const modelOptions = model && !rawModelOptions.includes(model) ? [model, ...rawModelOptions] : rawModelOptions;
  const endpointOptions =
    endpoint && !rawEndpointOptions.includes(endpoint) ? [endpoint, ...rawEndpointOptions] : rawEndpointOptions;
  const hasGhostApiKey = Boolean(apiKeyId) && !myKeys.some((k) => String(k.id) === apiKeyId);

  const {
    data: errData,
    isLoading: loadingErr,
    isFetching: fetchingErr,
    isPlaceholderData: errPlaceholder,
    isError: errListError,
    error: errListErrObj,
    refetch: refetchErrs,
  } = useQuery<{
    items: ErrorLogItem[];
    total?: number;
  }>({
    queryKey: ['member-errors', errPage],
    queryFn: ({ signal }) =>
      apiFetch(`/api/v1/me/errors?page=${errPage}&page_size=${ERR_PAGE_SIZE}`, { signal }),
    enabled: hasToken && tab === 'errors',
    placeholderData: keepPreviousData,
  });

  const total = usageData?.total ?? (usageData?.items?.length ?? 0);
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE));
  const errTotal = errData?.total ?? (errData?.items?.length ?? 0);
  const errTotalPages = Math.max(1, Math.ceil(errTotal / ERR_PAGE_SIZE));

  // Auto-clamp page when filtered total shrinks below current page (R2-091)
  useEffect(() => {
    if (!usagePlaceholder && usageData && page > totalPages) {
      setPage(totalPages);
    }
  }, [page, totalPages, usageData, usagePlaceholder]);

  useEffect(() => {
    if (!errPlaceholder && errData && errPage > errTotalPages) {
      setErrPage(errTotalPages);
    }
  }, [errData, errPage, errPlaceholder, errTotalPages]);

  const resetFilters = () => {
    setApiKeyId('');
    setModel('');
    setEndpoint('');
    setStream('all');
    setRange('7d');
    setPage(1);
  };

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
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
        <div className="flex flex-col gap-4">
          <div className="g-card p-4 flex flex-col gap-3">
            <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                API 密钥
                <select
                  value={apiKeyId}
                  onChange={(e) => {
                    setApiKeyId(e.target.value);
                    setPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部 API 密钥</option>
                  {hasGhostApiKey && (
                    <option value={apiKeyId}>已删除或不在列表中的密钥 (#{apiKeyId})</option>
                  )}
                  {myKeys.map((k) => (
                    <option key={k.id} value={k.id}>
                      {k.name} ({k.masked_key})
                    </option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                模型
                <select
                  value={model}
                  onChange={(e) => {
                    setModel(e.target.value);
                    setPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部模型</option>
                  {modelOptions.map((m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                端点
                <select
                  value={endpoint}
                  onChange={(e) => {
                    setEndpoint(e.target.value);
                    setPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="">全部端点</option>
                  {endpointOptions.map((ep) => (
                    <option key={ep} value={ep}>
                      {ep}
                    </option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                请求类型
                <select
                  value={stream}
                  onChange={(e) => {
                    setStream(e.target.value as 'all' | 'true' | 'false');
                    setPage(1);
                  }}
                  className="g-input text-[13px]"
                >
                  <option value="all">全部类型</option>
                  <option value="true">流式 (SSE/WS)</option>
                  <option value="false">非流式</option>
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                时间范围
                <select
                  value={range}
                  onChange={(e) => {
                    setRange(e.target.value as 'all' | '24h' | '7d' | '30d');
                    setPage(1);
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
                共 {total} 条记录
              </span>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => void refetchUsage()}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RefreshCw className={`w-3.5 h-3.5 ${fetchingUsage ? 'animate-spin' : ''}`} />
                  刷新
                </button>
                <button
                  type="button"
                  onClick={resetFilters}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RotateCcw className="w-3.5 h-3.5" />
                  重置
                </button>
              </div>
            </div>
          </div>

          <div className="g-card overflow-x-auto">
            <table aria-label="个人调用明细" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">API 密钥</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">模型</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">端点 / 类型</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">TTFT / 耗时</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">实扣额度</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {usageError ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--sem-red)]">
                      加载调用明细失败：{usageErrObj instanceof Error ? usageErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchUsage()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : loadingUsage ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--text-secondary)]">
                      加载中…
                    </td>
                  </tr>
                ) : (usageData?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={7} className="py-8 text-center text-[var(--text-secondary)]">
                      未找到匹配的调用记录
                    </td>
                  </tr>
                ) : (
                  (usageData?.items ?? []).map((item) => (
                    <tr key={item.id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={item.created_at} />
                      </td>
                      <td className="py-2.5 px-4 text-[12px] font-medium whitespace-nowrap">
                        {item.api_key_name ?? (item.api_key_id != null ? `#${item.api_key_id}` : '—')}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num font-medium whitespace-nowrap">
                        {item.model || '—'}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <div className="inline-flex items-center gap-1.5">
                          <span>{item.endpoint || '—'}</span>
                          <span className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                            {item.stream ? '流式' : '非流式'}
                          </span>
                        </div>
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                        {formatCompactNumber(item.input_tokens ?? 0)} /{' '}
                        <span className="text-[var(--sem-green)]">
                          {formatCompactNumber(item.cache_read_tokens ?? 0)}
                        </span>{' '}
                        / {formatCompactNumber(item.output_tokens ?? 0)}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        {formatDurationMs(item.first_token_ms)} / {formatDurationMs(item.duration_ms)}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right font-medium whitespace-nowrap">
                        {formatUsd(item.actual_cost ?? '0', 4)}
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
            {(totalPages > 1 || page > 1) && (
              <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                <span className="font-mono-num">
                  第 {page} / {totalPages} 页（共 {total} 条）
                </span>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={page <= 1 || usagePlaceholder}
                    onClick={() => setPage((p) => Math.max(1, p - 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                  </button>
                  <button
                    type="button"
                    disabled={page >= totalPages || usagePlaceholder}
                    onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    下一页 <ChevronRight className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>
            )}
          </div>
        </div>
      ) : (
        <div className="g-card overflow-x-auto">
          <div className="px-4 py-3 border-b border-[var(--border-hairline)] flex items-center justify-between gap-2">
            <span className="text-[12px] font-mono-num text-[var(--text-secondary)]">
              共 {errTotal} 条错误记录
            </span>
            <button
              type="button"
              onClick={() => void refetchErrs()}
              className="g-btn-outline px-3 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${fetchingErr ? 'animate-spin' : ''}`} />
              刷新
            </button>
          </div>
          <table aria-label="个人错误诊断记录" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                <th scope="col" className="py-2.5 px-4 font-medium">状态码 / 分类</th>
                <th scope="col" className="py-2.5 px-4 font-medium">模型 / 端点</th>
                <th scope="col" className="py-2.5 px-4 font-medium">安全诊断信息</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {errListError ? (
                <tr>
                  <td colSpan={4} className="py-8 text-center text-[var(--sem-red)]">
                    加载错误记录失败：{errListErrObj instanceof Error ? errListErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchErrs()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : loadingErr ? (
                <tr>
                  <td colSpan={4} className="py-8 text-center text-[var(--text-secondary)]">
                    加载中…
                  </td>
                </tr>
              ) : (errData?.items ?? []).length === 0 ? (
                <tr>
                  <td colSpan={4} className="py-8 text-center text-[var(--text-secondary)]">
                    近期无错误记录
                  </td>
                </tr>
              ) : (
                (errData?.items ?? []).map((item) => (
                  <tr key={item.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                      <RelativeTime iso={item.created_at} />
                    </td>
                    <td className="py-2.5 px-4 whitespace-nowrap">
                      <span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                        {item.status_code} · {item.category || 'error'}
                      </span>
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-[12px] text-[var(--text-secondary)]">
                      {item.model || '—'} · {item.endpoint || '—'}
                    </td>
                    <td className="py-2.5 px-4 text-[var(--text-primary)]">{item.message || '—'}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
          {(errTotalPages > 1 || errPage > 1) && (
            <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
              <span className="font-mono-num">
                第 {errPage} / {errTotalPages} 页（共 {errTotal} 条）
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
                  disabled={errPage >= errTotalPages || errPlaceholder}
                  onClick={() => setErrPage((p) => Math.min(errTotalPages, p + 1))}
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
  );
}
