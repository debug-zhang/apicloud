import { type KeyboardEvent, useEffect, useMemo, useRef, useState } from 'react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  AlertCircle,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Copy,
  Eye,
  RefreshCw,
  RotateCcw,
  Search,
} from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { EmptyState } from '../components/EmptyState';
import { ErrorDiagnosticModal } from '../components/ErrorDiagnosticModal';
import { RelativeTime } from '../components/RelativeTime';
import { useToast } from '../components/ToastProvider';
import type { ApiKeyItem, ErrorLogItem, UsageLogItem } from '../types';
import {
  DIAGNOSTIC_CATEGORY_OPTIONS,
  DIAGNOSTIC_STATUS_OPTIONS,
  diagnosticToneBadgeClass,
  getErrorCategoryMeta,
  getErrorPhaseMeta,
  hasActiveTextSelection,
  resolveErrorCategoryCode,
  summarizeUserAgent,
} from '../utils/errorDiagnostics';
import {
  copyToClipboard,
  formatCompactNumber,
  formatDurationMs,
  formatUsd,
} from '../utils/format';
import { type MemberKeysResponse, syncAuthMeQuotaFromKeysResponse } from '../utils/prefetch';

const PAGE_SIZE = 30;
const ERR_PAGE_SIZE = 30;

type MemberLogTab = 'usage' | 'errors';
type LogRange = 'all' | '24h' | '7d' | '30d';

function readLocationQuery(): {
  tab: MemberLogTab;
  range: LogRange;
  page: number;
  errPage: number;
} {
  if (typeof window === 'undefined') {
    return { tab: 'usage', range: '7d', page: 1, errPage: 1 };
  }
  const p = new URLSearchParams(window.location.search);
  const tab: MemberLogTab = p.get('tab') === 'errors' ? 'errors' : 'usage';
  const rawRange = p.get('range');
  const range: LogRange =
    rawRange === 'all' || rawRange === '24h' || rawRange === '7d' || rawRange === '30d'
      ? rawRange
      : '7d';
  const rawPage = Number(p.get('page'));
  const page = Number.isInteger(rawPage) && rawPage > 0 ? rawPage : 1;
  const rawErrPage = Number(p.get('err_page'));
  const errPage = Number.isInteger(rawErrPage) && rawErrPage > 0 ? rawErrPage : 1;
  return { tab, range, page, errPage };
}

function syncLocationQuery(next: {
  tab: MemberLogTab;
  range: LogRange;
  page: number;
  errPage: number;
}): void {
  if (typeof window === 'undefined') return;
  const p = new URLSearchParams(window.location.search);
  if (next.tab === 'errors') {
    p.set('tab', 'errors');
    p.delete('page');
    if (next.errPage > 1) p.set('err_page', String(next.errPage));
    else p.delete('err_page');
  } else {
    p.delete('tab');
    p.delete('err_page');
    if (next.page > 1) p.set('page', String(next.page));
    else p.delete('page');
  }
  if (next.range !== '7d') p.set('range', next.range);
  else p.delete('range');
  const qs = p.toString();
  const nextUrl = `${window.location.pathname}${qs ? `?${qs}` : ''}`;
  if (nextUrl !== `${window.location.pathname}${window.location.search}`) {
    window.history.replaceState(null, '', nextUrl);
  }
}

export function MemberUsageErrorsPage() {
  const [init] = useState(() => readLocationQuery());
  const [tab, setTab] = useState<MemberLogTab>(init.tab);
  const usageTabRef = useRef<HTMLButtonElement>(null);
  const errorsTabRef = useRef<HTMLButtonElement>(null);

  // Shared filter states across usage & error tabs
  const [apiKeyId, setApiKeyId] = useState('');
  const [model, setModel] = useState('');
  const [endpoint, setEndpoint] = useState('');
  const [stream, setStream] = useState<'all' | 'true' | 'false'>('all');
  const [range, setRange] = useState<LogRange>(init.range);
  const [page, setPage] = useState(init.page);
  const [errPage, setErrPage] = useState(init.errPage);
  const [errStatusCode, setErrStatusCode] = useState('');
  const [errCategory, setErrCategory] = useState('');
  const [errRequestId, setErrRequestId] = useState('');
  const [debouncedErrRequestId, setDebouncedErrRequestId] = useState('');
  const [selectedErr, setSelectedErr] = useState<ErrorLogItem | null>(null);
  const [cachedModels, setCachedModels] = useState<string[]>([]);
  const [cachedEndpoints, setCachedEndpoints] = useState<string[]>([]);
  const toast = useToast();

  useEffect(() => {
    const trimmed = errRequestId.trim();
    if (trimmed === debouncedErrRequestId) return;
    const timer = setTimeout(() => {
      setDebouncedErrRequestId(trimmed);
    }, 300);
    return () => clearTimeout(timer);
  }, [errRequestId, debouncedErrRequestId]);

  useEffect(() => {
    if (typeof window === 'undefined') return;
    const onPopState = () => {
      const next = readLocationQuery();
      setTab(next.tab);
      setRange(next.range);
      setPage(next.page);
      setErrPage(next.errPage);
    };
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  const selectTab = (next: MemberLogTab) => {
    setTab(next);
    syncLocationQuery({ tab: next, range, page, errPage });
  };

  const selectRange = (nextRange: LogRange) => {
    setRange(nextRange);
    setPage(1);
    setErrPage(1);
    syncLocationQuery({ tab, range: nextRange, page: 1, errPage: 1 });
  };

  const updateUsagePage = (nextPage: number) => {
    setPage(nextPage);
    syncLocationQuery({ tab, range, page: nextPage, errPage });
  };

  const updateErrPage = (nextErrPage: number) => {
    setErrPage(nextErrPage);
    syncLocationQuery({ tab, range, page, errPage: nextErrPage });
  };

  const resetPagesForFilter = () => {
    setPage(1);
    setErrPage(1);
    syncLocationQuery({ tab, range, page: 1, errPage: 1 });
  };

  const handleTabKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    let next: MemberLogTab | null = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
      next = tab === 'usage' ? 'errors' : 'usage';
    } else if (e.key === 'Home') {
      next = 'usage';
    } else if (e.key === 'End') {
      next = 'errors';
    }
    if (!next) return;
    e.preventDefault();
    selectTab(next);
    if (next === 'usage') {
      usageTabRef.current?.focus();
    } else {
      errorsTabRef.current?.focus();
    }
  };

  const qc = useQueryClient();
  const hasToken = Boolean(getStoredToken());

  const { data: myKeys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['member-keys'],
    queryFn: async ({ signal }) => {
      const reqToken = getStoredToken();
      const res = await apiFetch<MemberKeysResponse>('/api/v1/me/keys', { signal });
      syncAuthMeQuotaFromKeysResponse(qc, reqToken, res);
      return res.keys ?? [];
    },
    enabled: hasToken,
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

  const buildErrorParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(errPage));
    p.set('page_size', String(ERR_PAGE_SIZE));
    p.set('range', range);
    if (apiKeyId) p.set('api_key_id', apiKeyId);
    if (model.trim()) p.set('model', model.trim());
    if (endpoint.trim()) p.set('endpoint', endpoint.trim());
    if (errStatusCode) p.set('status_code', errStatusCode);
    if (errCategory) p.set('error_category', errCategory);
    if (debouncedErrRequestId) p.set('request_id', debouncedErrRequestId);
    return p.toString();
  };

  const apiKeyNameMap = useMemo(
    () => new Map(myKeys.map((k) => [k.id, k.name])),
    [myKeys],
  );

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
    enabled: hasToken,
    placeholderData: keepPreviousData,
  });

  useEffect(() => {
    if (usageData?.filter_options?.models) setCachedModels(usageData.filter_options.models);
    if (usageData?.filter_options?.endpoints) setCachedEndpoints(usageData.filter_options.endpoints);
  }, [usageData?.filter_options]);

  const rawModelOptions = usageData?.filter_options?.models ?? cachedModels;
  const rawEndpointOptions = usageData?.filter_options?.endpoints ?? cachedEndpoints;
  const modelOptions =
    model && !rawModelOptions.includes(model) ? [model, ...rawModelOptions] : rawModelOptions;
  const endpointOptions =
    endpoint && !rawEndpointOptions.includes(endpoint)
      ? [endpoint, ...rawEndpointOptions]
      : rawEndpointOptions;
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
    queryKey: [
      'member-errors',
      errPage,
      range,
      apiKeyId,
      model,
      endpoint,
      errStatusCode,
      errCategory,
      debouncedErrRequestId,
    ],
    queryFn: ({ signal }) => apiFetch(`/api/v1/me/errors?${buildErrorParams()}`, { signal }),
    enabled: hasToken,
    placeholderData: keepPreviousData,
  });

  const hasHiddenErrFilter = Boolean(errStatusCode || errCategory || debouncedErrRequestId);

  const hasUsageData = usageData !== undefined;
  const hasErrData = errData !== undefined;
  const total = usageData?.total ?? (usageData?.items?.length ?? 0);
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE));
  const errTotal = errData?.total ?? (errData?.items?.length ?? 0);
  const errTotalPages = Math.max(1, Math.ceil(errTotal / ERR_PAGE_SIZE));

  const usageBadgeIsError = usageError && !hasUsageData;
  const usageBadgeLabel = hasUsageData
    ? formatCompactNumber(total)
    : usageError
      ? '!'
      : '—';
  const errBadgeIsError = errListError && !hasErrData;
  const errBadgeHasCount = hasErrData && errTotal > 0;
  const errBadgeIsAlert = errBadgeHasCount || errBadgeIsError;
  const errBadgeLabel = hasErrData
    ? formatCompactNumber(errTotal)
    : errListError
      ? '!'
      : '—';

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

  const handleRefreshAll = () => {
    void refetchUsage();
    void refetchErrs();
  };

  const resetFilters = () => {
    setApiKeyId('');
    setModel('');
    setEndpoint('');
    setStream('all');
    setErrStatusCode('');
    setErrCategory('');
    setErrRequestId('');
    setDebouncedErrRequestId('');
    setRange('7d');
    setPage(1);
    setErrPage(1);
    syncLocationQuery({ tab, range: '7d', page: 1, errPage: 1 });
  };

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <h1 className="text-[24px] font-semibold tracking-tight">调用明细与错误诊断</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5 text-pretty">
            查看您名下 API Key 的实时调用记录、Token 缓存命中与安全错误诊断
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2.5 max-w-full sm:shrink-0">
          <div
            role="tablist"
            aria-label="调用日志视图切换"
            className="inline-flex items-center rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)] max-w-full overflow-x-auto"
          >
            <button
              ref={usageTabRef}
              type="button"
              role="tab"
              id="member-logs-tab-usage"
              tabIndex={tab === 'usage' ? 0 : -1}
              aria-selected={tab === 'usage'}
              aria-controls={tab === 'usage' ? 'member-logs-panel-usage' : undefined}
              onClick={() => selectTab('usage')}
              onKeyDown={handleTabKeyDown}
              className={`px-3 sm:px-3.5 py-1.5 rounded-full text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 transition-colors cursor-pointer ${
                tab === 'usage'
                  ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                  : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
              }`}
            >
              <span>调用明细</span>
              <span
                title={usageBadgeIsError ? '调用明细加载失败，点击查看详情' : undefined}
                className={`px-1.5 py-0.5 rounded-full text-[11px] font-mono-num ${
                  usageBadgeIsError
                    ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-semibold'
                    : tab === 'usage'
                      ? 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                      : 'bg-[var(--bg-surface)]/80 text-[var(--text-secondary)]'
                }`}
              >
                {usageBadgeLabel}
              </span>
            </button>
            <button
              ref={errorsTabRef}
              type="button"
              role="tab"
              id="member-logs-tab-errors"
              tabIndex={tab === 'errors' ? 0 : -1}
              aria-selected={tab === 'errors'}
              aria-controls={tab === 'errors' ? 'member-logs-panel-errors' : undefined}
              onClick={() => selectTab('errors')}
              onKeyDown={handleTabKeyDown}
              className={`px-3 sm:px-3.5 py-1.5 rounded-full text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 transition-colors cursor-pointer ${
                tab === 'errors'
                  ? 'bg-[var(--bg-surface)] text-[var(--sem-red)] shadow-xs'
                  : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
              }`}
            >
              <span>错误诊断</span>
              <span
                title={errBadgeIsError ? '错误记录加载失败，点击查看详情' : undefined}
                className={`px-1.5 py-0.5 rounded-full text-[11px] font-mono-num inline-flex items-center gap-1 ${
                  errBadgeIsAlert
                    ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-semibold'
                    : tab === 'errors'
                      ? 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                      : 'bg-[var(--bg-surface)]/80 text-[var(--text-secondary)]'
                }`}
              >
                {errBadgeHasCount && (
                  <span className="w-1.5 h-1.5 rounded-full bg-[var(--sem-red)]" aria-hidden />
                )}
                {errBadgeLabel}
              </span>
            </button>
          </div>
          <button
            type="button"
            onClick={handleRefreshAll}
            className="g-btn-outline px-3.5 py-1.5 text-[12px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${fetchingUsage || fetchingErr ? 'animate-spin' : ''}`} />
            刷新
          </button>
        </div>
      </div>

      {/* Shared adaptive filter toolbar (5 cols on usage tab, 4 cols on errors tab) */}
      <div className="g-card p-4 flex flex-col gap-3">
        <div
          className={`grid grid-cols-1 sm:grid-cols-2 ${
            tab === 'usage' ? 'lg:grid-cols-5' : 'lg:grid-cols-4'
          } gap-3`}
        >
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            API 密钥
            <select
              value={apiKeyId}
              onChange={(e) => {
                setApiKeyId(e.target.value);
                resetPagesForFilter();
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
                resetPagesForFilter();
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
                resetPagesForFilter();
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
          {tab === 'usage' && (
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              请求类型
              <select
                value={stream}
                onChange={(e) => {
                  setStream(e.target.value as 'all' | 'true' | 'false');
                  updateUsagePage(1);
                }}
                className="g-input text-[13px]"
              >
                <option value="all">全部类型</option>
                <option value="true">流式 (SSE/WS)</option>
                <option value="false">非流式</option>
              </select>
            </label>
          )}
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            时间范围
            <select
              value={range}
              onChange={(e) => {
                selectRange(e.target.value as LogRange);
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
        {tab === 'errors' && (
          <div className="grid grid-cols-1 sm:grid-cols-3 gap-3 pt-2 border-t border-[var(--border-hairline)]">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              状态码
              <select
                aria-label="按错误状态码筛选"
                value={errStatusCode}
                onChange={(e) => {
                  setErrStatusCode(e.target.value);
                  updateErrPage(1);
                }}
                className="g-input text-[13px]"
              >
                <option value="">全部状态码</option>
                {DIAGNOSTIC_STATUS_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              错误分类
              <select
                aria-label="按错误分类筛选"
                value={errCategory}
                onChange={(e) => {
                  setErrCategory(e.target.value);
                  updateErrPage(1);
                }}
                className="g-input text-[13px]"
              >
                <option value="">全部错误分类</option>
                {DIAGNOSTIC_CATEGORY_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              Request ID 追踪
              <div className="relative">
                <Search className="w-3.5 h-3.5 text-[var(--text-tertiary)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
                <input
                  aria-label="按 Request ID 搜索"
                  value={errRequestId}
                  onChange={(e) => {
                    setErrRequestId(e.target.value);
                    if (errPage !== 1) updateErrPage(1);
                  }}
                  placeholder="粘贴 req_... 快速定位请求"
                  className="g-input w-full pl-8 text-[13px] font-mono-num"
                />
              </div>
            </label>
          </div>
        )}
        <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
          <div className="flex flex-wrap items-center gap-2 text-[12px] text-[var(--text-tertiary)] font-mono-num">
            <span>
              {hasUsageData
                ? `共 ${total} 条调用记录`
                : usageError
                  ? '调用记录加载失败'
                  : '调用记录加载中…'}{' '}
              ·{' '}
              {hasErrData
                ? `${errTotal} 条错误记录`
                : errListError
                  ? '错误记录加载失败'
                  : '错误记录加载中…'}
            </span>
            {tab === 'usage' && errBadgeHasCount && (
              <button
                type="button"
                onClick={() => selectTab('errors')}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-sans font-medium bg-[var(--sem-red-bg)] text-[var(--sem-red)] hover:opacity-85 cursor-pointer"
              >
                <AlertCircle className="w-3 h-3" />
                查看 {errTotal} 条错误诊断{hasHiddenErrFilter ? '（已筛选）' : ''}
              </button>
            )}
            {tab === 'usage' && errBadgeIsError && (
              <button
                type="button"
                onClick={() => selectTab('errors')}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-sans font-medium bg-[var(--sem-red-bg)] text-[var(--sem-red)] hover:opacity-85 cursor-pointer"
              >
                <AlertCircle className="w-3 h-3" />
                查看错误诊断异常
              </button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={handleRefreshAll}
              className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${fetchingUsage || fetchingErr ? 'animate-spin' : ''}`} />
              刷新全部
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

      {tab === 'usage' ? (
        <div
          role="tabpanel"
          id="member-logs-panel-usage"
          aria-labelledby="member-logs-tab-usage"
          className="g-card overflow-x-auto"
        >
          <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold flex items-center justify-between gap-2">
            <span>调用明细</span>
            <span className="text-[12px] font-normal font-mono-num text-[var(--text-tertiary)]">
              {hasUsageData ? `共 ${total} 条` : usageError ? '加载失败' : '加载中…'}
            </span>
          </div>
          <table aria-label="个人调用明细" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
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
                        <span className="px-1.5 py-0.5 rounded-full text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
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
                  onClick={() => updateUsagePage(Math.max(1, page - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={page >= totalPages || usagePlaceholder}
                  onClick={() => updateUsagePage(Math.min(totalPages, page + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
        </div>
      ) : (
        <div
          role="tabpanel"
          id="member-logs-panel-errors"
          aria-labelledby="member-logs-tab-errors"
          className="g-card overflow-x-auto"
        >
          <div className="px-4 py-3 border-b border-[var(--border-hairline)] text-[14px] font-semibold flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-baseline gap-2">
              <span>错误诊断</span>
              <span className="text-[11px] font-normal text-[var(--text-tertiary)]">
                按上方「API 密钥」「模型」「端点」与「时间范围」筛选，点击任意行查看完整诊断详情
              </span>
            </div>
            <span className="text-[12px] font-normal font-mono-num text-[var(--text-tertiary)]">
              {hasErrData ? `共 ${errTotal} 条` : errListError ? '加载失败' : '加载中…'}
            </span>
          </div>
          <table aria-label="个人错误诊断记录" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                <th scope="col" className="py-2.5 px-4 font-medium">API 密钥 / 分组</th>
                <th scope="col" className="py-2.5 px-4 font-medium">模型 / 端点</th>
                <th scope="col" className="py-2.5 px-4 font-medium">状态与归因</th>
                <th scope="col" className="py-2.5 px-4 font-medium">安全诊断信息</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">详情</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {errListError ? (
                <tr>
                  <td colSpan={6} className="py-8 text-center text-[var(--sem-red)]">
                    加载错误记录失败：{errListErrObj instanceof Error ? errListErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchErrs()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : loadingErr ? (
                <tr>
                  <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                    加载中…
                  </td>
                </tr>
              ) : (errData?.items ?? []).length === 0 ? (
                <tr>
                  <td colSpan={6}>
                    <EmptyState
                      icon={<CheckCircle2 className="w-5 h-5 text-[var(--sem-green)]" />}
                      title="无错误记录"
                      description="当前筛选范围内未检测到异常请求。"
                    />
                  </td>
                </tr>
              ) : (
                (errData?.items ?? []).map((item) => {
                  const catCode = resolveErrorCategoryCode(item);
                  const catMeta = getErrorCategoryMeta(catCode, item.status_code);
                  const phaseMeta = getErrorPhaseMeta(item.error_phase);
                  const keyLabel =
                    item.api_key_name ||
                    (item.api_key_id != null
                      ? apiKeyNameMap.get(item.api_key_id) || `#${item.api_key_id}`
                      : '—');
                  const uaSummary = item.user_agent ? summarizeUserAgent(item.user_agent) : null;
                  return (
                    <tr
                      key={item.id}
                      onClick={() => {
                        if (hasActiveTextSelection()) return;
                        setSelectedErr(item);
                      }}
                      className="hover:bg-[var(--bg-surface-hover)] cursor-pointer align-top"
                    >
                      <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={item.created_at} />
                      </td>
                      <td className="py-2.5 px-4 text-[12px] whitespace-nowrap">
                        <div className="font-medium text-[var(--text-primary)]">{keyLabel}</div>
                        {item.group_name && (
                          <span className="inline-block mt-0.5 px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                            {item.group_name}
                          </span>
                        )}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">
                        <div className="flex flex-col gap-0.5">
                          <span>{item.model || '—'}</span>
                          {item.endpoint && (
                            <span className="text-[11px] text-[var(--text-tertiary)]">
                              {item.endpoint}
                            </span>
                          )}
                        </div>
                      </td>
                      <td className="py-2.5 px-4 whitespace-nowrap">
                        <div className="flex flex-col gap-1">
                          <div className="inline-flex flex-wrap items-center gap-1.5">
                            <span
                              className={`font-mono-num text-[11px] font-medium px-2 py-0.5 rounded-full ${diagnosticToneBadgeClass(catMeta.tone)}`}
                            >
                              {item.status_code ?? '—'} · {catMeta.label}
                            </span>
                            {typeof item.duration_ms === 'number' && item.duration_ms > 0 && (
                              <span className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                                {formatDurationMs(item.duration_ms)}
                              </span>
                            )}
                          </div>
                          <div className="inline-flex items-center gap-1.5 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                            <span>{item.error_phase ? phaseMeta.label : item.category || 'error'}</span>
                            <span>· {catCode}</span>
                          </div>
                        </div>
                      </td>
                      <td className="py-2.5 px-4 min-w-[240px] break-words">
                        <div className="text-[var(--text-primary)]">{item.message || '—'}</div>
                        <div className="mt-0.5 text-[11px] text-[var(--text-secondary)]">
                          {catMeta.userHint}
                        </div>
                        {(item.request_id || uaSummary) && (
                          <div className="mt-1 flex flex-wrap items-center gap-2 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                            {item.request_id && (
                              <button
                                type="button"
                                onClick={(ev) => {
                                  ev.stopPropagation();
                                  void copyToClipboard(item.request_id).then((ok) => {
                                    if (ok) toast.success('已复制 Request ID');
                                    else toast.error('复制失败');
                                  });
                                }}
                                title="点击复制 Request ID"
                                className="inline-flex items-center gap-1 hover:text-[var(--brand-primary)] cursor-pointer"
                              >
                                <span>{item.request_id}</span>
                                <Copy className="w-3 h-3" />
                              </button>
                            )}
                            {uaSummary && <span>· {uaSummary}</span>}
                          </div>
                        )}
                      </td>
                      <td className="py-2.5 px-4 text-right whitespace-nowrap">
                        <button
                          type="button"
                          onClick={(ev) => {
                            ev.stopPropagation();
                            setSelectedErr(item);
                          }}
                          aria-label={`查看错误 ${item.request_id || item.id} 详情`}
                          className="g-btn-outline px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer"
                        >
                          <Eye className="w-3 h-3" />
                          详情
                        </button>
                      </td>
                    </tr>
                  );
                })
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
                  onClick={() => updateErrPage(Math.max(1, errPage - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={errPage >= errTotalPages || errPlaceholder}
                  onClick={() => updateErrPage(Math.min(errTotalPages, errPage + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
        </div>
      )}

      <ErrorDiagnosticModal
        item={selectedErr}
        audience="member"
        onClose={() => setSelectedErr(null)}
        resolvedApiKeyLabel={
          selectedErr?.api_key_name ||
          (selectedErr?.api_key_id != null
            ? apiKeyNameMap.get(selectedErr.api_key_id) || `#${selectedErr.api_key_id}`
            : undefined)
        }
      />
    </div>
  );
}
