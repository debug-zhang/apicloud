import { useState, type ReactElement, type ReactNode } from 'react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, type RenderOptions, type RenderResult } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { vi } from 'vitest';
import { setStoredToken, shouldRetryQuery } from '../api/client';
import { ToastProvider } from '../components/ToastProvider';
import { I18nContext, translate, type Locale } from '../i18n';
import type {
  AccountItem,
  AdminUserItem,
  ApiKeyItem,
  AuditLogItem,
  ChannelMonitorResponse,
  ChannelMonitorSlot,
  ErrorLogItem,
  GroupItem,
  ProxyItem,
  PublicSettings,
  QuotaWindow,
  TeamItem,
  TeamMemberItem,
  TeamMembership,
  TeamOverviewResponse,
  TeamPoolItem,
  UsageLogItem,
  UserProfile,
} from '../types';

export function createTestQueryClient(): QueryClient {
  return new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        gcTime: 0,
        staleTime: 0,
        refetchOnWindowFocus: false,
      },
      mutations: {
        retry: false,
      },
    },
  });
}

export function createProdLikeQueryClient(): QueryClient {
  return new QueryClient({
    defaultOptions: {
      queries: {
        staleTime: 15_000,
        gcTime: 60_000,
        retry: shouldRetryQuery,
        refetchOnWindowFocus: false,
      },
      mutations: {
        retry: false,
      },
    },
  });
}

export interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T | PromiseLike<T>) => void;
  reject: (reason?: unknown) => void;
}

export function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export interface RenderWithProvidersOptions extends Omit<RenderOptions, 'wrapper'> {
  queryClient?: QueryClient;
  locale?: Locale;
  /** If provided, stores this bearer token in localStorage before rendering. */
  token?: string | null;
  /** If provided, sets window.location via history.replaceState before rendering. */
  initialPath?: string;
}

export interface RenderWithProvidersResult extends RenderResult {
  queryClient: QueryClient;
  user: ReturnType<typeof userEvent.setup>;
}

function TestProviders({
  children,
  queryClient,
  initialLocale,
}: {
  children: ReactNode;
  queryClient: QueryClient;
  initialLocale: Locale;
}) {
  const [locale, setLocale] = useState<Locale>(initialLocale);
  return (
    <QueryClientProvider client={queryClient}>
      <I18nContext.Provider
        value={{
          locale,
          setLocale,
          t: (k) => translate(locale, k),
        }}
      >
        <ToastProvider>{children}</ToastProvider>
      </I18nContext.Provider>
    </QueryClientProvider>
  );
}

export function renderWithProviders(
  ui: ReactElement,
  options: RenderWithProvidersOptions = {},
): RenderWithProvidersResult {
  const {
    queryClient = createTestQueryClient(),
    locale = 'zh-CN',
    token,
    initialPath,
    ...renderOptions
  } = options;

  if (token !== undefined) {
    setStoredToken(token);
  }
  if (initialPath !== undefined && typeof window !== 'undefined') {
    window.history.replaceState(null, '', initialPath);
  }

  const user = userEvent.setup();
  const result = render(ui, {
    wrapper: ({ children }) => (
      <TestProviders queryClient={queryClient} initialLocale={locale}>
        {children}
      </TestProviders>
    ),
    ...renderOptions,
  });

  return {
    ...result,
    queryClient,
    user,
  };
}

// ============================================================================
// Programmable Mock Fetch Router
// ============================================================================

export type HttpMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE' | 'HEAD' | 'OPTIONS' | 'ANY';

export type RoutePattern =
  | string
  | RegExp
  | ((url: URL, init?: RequestInit) => boolean);

export interface MockFetchContext {
  url: URL;
  rawUrl: string;
  pathname: string;
  searchParams: URLSearchParams;
  method: string;
  headers: Headers;
  bodyText: string;
  json: <T = unknown>() => T;
  init?: RequestInit;
}

export interface MockResponseSpec {
  status?: number;
  body?: unknown;
  headers?: Record<string, string>;
  contentType?: string;
  delayMs?: number;
}

export type MockRouteResult =
  | Response
  | MockResponseSpec
  | Record<string, unknown>
  | readonly unknown[]
  | object
  | string
  | number
  | boolean
  | null
  | undefined;

export type MockRouteHandler =
  | ((ctx: MockFetchContext) => MockRouteResult | Promise<MockRouteResult>)
  | MockRouteResult;

export interface RecordedFetchCall {
  method: string;
  rawUrl: string;
  url: URL;
  pathname: string;
  searchParams: URLSearchParams;
  headers: Headers;
  bodyText: string;
  json: <T = unknown>() => T;
}

export interface FetchRouteDef {
  method?: HttpMethod;
  path: RoutePattern;
  handler: MockRouteHandler;
  once?: boolean;
}

export interface FetchRouterOptions {
  /** Behavior when no registered route matches: '404' (default) or 'error'. */
  onUnhandled?: '404' | 'error' | ((ctx: MockFetchContext) => Response | Promise<Response>);
}

export function jsonResponse(
  data: unknown,
  status = 200,
  extraHeaders: Record<string, string> = {},
): Response {
  return new Response(status === 204 ? null : JSON.stringify(data), {
    status,
    headers: {
      ...(status === 204 ? {} : { 'content-type': 'application/json' }),
      ...extraHeaders,
    },
  });
}

export function apiErrorResponse(
  status: number,
  code: string,
  message: string,
  extraHeaders: Record<string, string> = {},
): Response {
  return jsonResponse({ error: { code, message } }, status, extraHeaders);
}

export function htmlResponse(html: string, status = 200): Response {
  return new Response(html, {
    status,
    headers: { 'content-type': 'text/html; charset=utf-8' },
  });
}

function isMockResponseSpec(val: unknown): val is MockResponseSpec {
  if (!val || typeof val !== 'object' || Array.isArray(val) || val instanceof Response) {
    return false;
  }
  const rec = val as Record<string, unknown>;
  const specKeys = new Set(['status', 'body', 'headers', 'contentType', 'delayMs']);
  const keys = Object.keys(rec);
  return keys.length > 0 && keys.every((k) => specKeys.has(k)) && (
    typeof rec.status === 'number' ||
    typeof rec.delayMs === 'number' ||
    typeof rec.contentType === 'string' ||
    'body' in rec
  );
}

function matchesPattern(pattern: RoutePattern, url: URL, init?: RequestInit): boolean {
  if (typeof pattern === 'function') {
    return pattern(url, init);
  }
  if (pattern instanceof RegExp) {
    return pattern.test(`${url.pathname}${url.search}`) || pattern.test(url.pathname);
  }
  if (pattern.includes('?')) {
    return `${url.pathname}${url.search}` === pattern;
  }
  return url.pathname === pattern;
}

async function normalizeToResponse(
  result: MockRouteResult,
  signal?: AbortSignal | null,
): Promise<Response> {
  if (result instanceof Response) {
    return result;
  }
  if (isMockResponseSpec(result)) {
    if (result.delayMs && result.delayMs > 0) {
      await new Promise<void>((resolve, reject) => {
        if (signal?.aborted) {
          reject(signal.reason ?? new DOMException('Aborted', 'AbortError'));
          return;
        }
        const timer = setTimeout(() => {
          signal?.removeEventListener('abort', onAbort);
          resolve();
        }, result.delayMs);
        const onAbort = () => {
          clearTimeout(timer);
          reject(signal?.reason ?? new DOMException('Aborted', 'AbortError'));
        };
        signal?.addEventListener('abort', onAbort, { once: true });
      });
    }
    const status = result.status ?? 200;
    if (status === 204) {
      return new Response(null, { status: 204, headers: result.headers });
    }
    const contentType = result.contentType ?? 'application/json';
    const rawBody =
      contentType.includes('application/json') && typeof result.body !== 'string'
        ? JSON.stringify(result.body ?? {})
        : String(result.body ?? '');
    return new Response(rawBody, {
      status,
      headers: {
        'content-type': contentType,
        ...(result.headers ?? {}),
      },
    });
  }
  return jsonResponse(result, 200);
}

export interface MockFetchRouter {
  fetch: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;
  calls: RecordedFetchCall[];
  unhandledCalls: RecordedFetchCall[];
  on: (method: HttpMethod, path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  once: (method: HttpMethod, path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  get: (path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  post: (path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  put: (path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  patch: (path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  delete: (path: RoutePattern, handler: MockRouteHandler) => MockFetchRouter;
  callsFor: (path: RoutePattern, method?: HttpMethod) => RecordedFetchCall[];
  lastCall: (path: RoutePattern, method?: HttpMethod) => RecordedFetchCall | undefined;
  clearCalls: () => void;
  reset: (nextRoutes?: FetchRouteDef[]) => void;
}

export function createFetchRouter(
  initialRoutes: FetchRouteDef[] = [],
  options: FetchRouterOptions = {},
): MockFetchRouter {
  const routes: Array<{ method: HttpMethod; path: RoutePattern; handler: MockRouteHandler; once: boolean }> =
    initialRoutes.map((r) => ({
      method: r.method ?? 'GET',
      path: r.path,
      handler: r.handler,
      once: Boolean(r.once),
    }));
  const calls: RecordedFetchCall[] = [];
  const unhandledCalls: RecordedFetchCall[] = [];

  const fetchImpl = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const rawUrl =
      typeof input === 'string'
        ? input
        : input instanceof URL
          ? input.toString()
          : input.url;
    const base = typeof window !== 'undefined' && window.location?.origin
      ? window.location.origin
      : 'http://localhost';
    const url = new URL(rawUrl, base);
    const method = (
      init?.method ??
      (typeof input !== 'string' && !(input instanceof URL) ? input.method : undefined) ??
      'GET'
    ).toUpperCase();
    const headers = new Headers(
      init?.headers ??
        (typeof input !== 'string' && !(input instanceof URL) ? input.headers : undefined),
    );
    const bodyText = typeof init?.body === 'string' ? init.body : '';
    const ctx: MockFetchContext = {
      url,
      rawUrl,
      pathname: url.pathname,
      searchParams: url.searchParams,
      method,
      headers,
      bodyText,
      json: <T = unknown>() => (bodyText ? (JSON.parse(bodyText) as T) : ({} as T)),
      init,
    };

    const recorded: RecordedFetchCall = {
      method,
      rawUrl,
      url,
      pathname: url.pathname,
      searchParams: url.searchParams,
      headers,
      bodyText,
      json: ctx.json,
    };
    calls.push(recorded);

    // Search from most recently registered route so test-level overrides win over defaults
    for (let i = routes.length - 1; i >= 0; i -= 1) {
      const route = routes[i];
      if (route.method !== 'ANY' && route.method !== method) continue;
      if (!matchesPattern(route.path, url, init)) continue;
      if (route.once) {
        routes.splice(i, 1);
      }
      const res =
        typeof route.handler === 'function'
          ? await (route.handler as (c: MockFetchContext) => MockRouteResult | Promise<MockRouteResult>)(ctx)
          : route.handler;
      return normalizeToResponse(res, init?.signal);
    }

    unhandledCalls.push(recorded);
    if (typeof options.onUnhandled === 'function') {
      return options.onUnhandled(ctx);
    }
    if (options.onUnhandled === 'error') {
      throw new Error(`Unhandled mock fetch: ${method} ${url.pathname}${url.search}`);
    }
    return apiErrorResponse(
      404,
      'MOCK_ROUTE_NOT_FOUND',
      `Unhandled mock fetch: ${method} ${url.pathname}${url.search}`,
    );
  };

  const router: MockFetchRouter = {
    fetch: fetchImpl,
    calls,
    unhandledCalls,
    on(method, path, handler) {
      routes.push({ method, path, handler, once: false });
      return router;
    },
    once(method, path, handler) {
      routes.push({ method, path, handler, once: true });
      return router;
    },
    get(path, handler) {
      return router.on('GET', path, handler);
    },
    post(path, handler) {
      return router.on('POST', path, handler);
    },
    put(path, handler) {
      return router.on('PUT', path, handler);
    },
    patch(path, handler) {
      return router.on('PATCH', path, handler);
    },
    delete(path, handler) {
      return router.on('DELETE', path, handler);
    },
    callsFor(path, method) {
      return calls.filter(
        (c) =>
          (!method || method === 'ANY' || c.method === method) &&
          matchesPattern(path, c.url),
      );
    },
    lastCall(path, method) {
      const matched = router.callsFor(path, method);
      return matched[matched.length - 1];
    },
    clearCalls() {
      calls.length = 0;
      unhandledCalls.length = 0;
    },
    reset(nextRoutes = []) {
      routes.length = 0;
      for (const r of nextRoutes) {
        routes.push({
          method: r.method ?? 'GET',
          path: r.path,
          handler: r.handler,
          once: Boolean(r.once),
        });
      }
      calls.length = 0;
      unhandledCalls.length = 0;
    },
  };

  return router;
}

export function installFetchMock(
  initialRoutes: FetchRouteDef[] = [],
  options: FetchRouterOptions = {},
) {
  const router = createFetchRouter(initialRoutes, options);
  const mockFetch = vi.fn(router.fetch);
  vi.stubGlobal('fetch', mockFetch);
  return {
    router,
    mockFetch,
    restore: () => {
      vi.unstubAllGlobals();
    },
  };
}

// ============================================================================
// Reusable Typed Fixtures
// ============================================================================

const FIXED_ISO = '2026-04-01T08:00:00.000Z';

export function createQuotaWindow(overrides: Partial<QuotaWindow> = {}): QuotaWindow {
  return {
    limit_5h: '50.00',
    limit_1d: '100.00',
    limit_7d: '500.00',
    limit_total: null,
    usage_5h: '12.50',
    usage_1d: '25.00',
    usage_7d: '120.00',
    usage_total: '450.00',
    window_5h_start: FIXED_ISO,
    window_1d_start: FIXED_ISO,
    window_7d_start: FIXED_ISO,
    ...overrides,
  };
}

export function createTeamMembership(overrides: Partial<TeamMembership> = {}): TeamMembership {
  return {
    team_id: 10,
    team_name: 'Platform SRE',
    team_slug: 'platform-sre',
    team_role: 'member',
    join_status: 'active',
    default_group_id: 1,
    ...overrides,
  };
}

export function createAdminUser(overrides: Partial<UserProfile> = {}): UserProfile {
  return {
    id: 1,
    email: 'admin@example.com',
    username: 'Admin User',
    role: 'admin',
    status: 'active',
    concurrency_limit: 50,
    rpm_limit: 600,
    quota: createQuotaWindow({
      limit_5h: null,
      limit_1d: null,
      limit_7d: null,
      limit_total: null,
    }),
    team: null,
    must_change_password: false,
    last_login_at: FIXED_ISO,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createMemberUser(overrides: Partial<UserProfile> = {}): UserProfile {
  return {
    id: 2,
    email: 'alice@example.com',
    username: 'Alice Member',
    role: 'member',
    status: 'active',
    concurrency_limit: 5,
    rpm_limit: 60,
    quota: createQuotaWindow(),
    team: createTeamMembership(),
    must_change_password: false,
    last_login_at: FIXED_ISO,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createOnboardingMemberUser(overrides: Partial<UserProfile> = {}): UserProfile {
  return createMemberUser({
    id: 3,
    email: 'newbie@example.com',
    username: 'Newbie Member',
    team: null,
    ...overrides,
  });
}

export function createTlUser(overrides: Partial<UserProfile> = {}): UserProfile {
  return createMemberUser({
    id: 4,
    email: 'lead@example.com',
    username: 'Team Lead',
    team: createTeamMembership({ team_role: 'tl' }),
    ...overrides,
  });
}

export function createTeamItem(overrides: Partial<TeamItem> = {}): TeamItem {
  return {
    id: 10,
    name: 'Platform SRE',
    slug: 'platform-sre',
    description: 'Core infrastructure team',
    status: 'active',
    join_policy: 'open',
    has_join_code: false,
    inherit_default_quota_on_open_join: true,
    default_quota_5h: '50.00',
    default_quota_1d: '100.00',
    default_quota_7d: '500.00',
    default_quota_total: null,
    default_concurrency: 5,
    default_rpm_limit: 60,
    default_group_id: 1,
    default_group_name: 'Default Pool',
    group_ids: [1],
    member_count: 8,
    pending_count: 1,
    tl_count: 1,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createAccountItem(overrides: Partial<AccountItem> = {}): AccountItem {
  return {
    id: 100,
    name: 'openai-oauth-01',
    email: 'acct01@openai.example',
    auth_type: 'oauth',
    plan_type: 'team',
    status: 'active',
    schedulable: true,
    codex_cli_only: false,
    codex_fingerprint_mode: 'session',
    effective_fingerprint_mode: 'session',
    default_fingerprint_mode: 'off',
    auto_pause_5h_threshold: null,
    auto_pause_7d_threshold: 85,
    effective_pause_5h_threshold: 0,
    effective_pause_7d_threshold: 85,
    default_pause_5h_threshold: 0,
    default_pause_7d_threshold: 80,
    runtime_status: 'active',
    sort_tier: 0,
    runtime_reason: null,
    usage_5h_percent: 24,
    usage_7d_percent: 42,
    codex_5h_reset_at: FIXED_ISO,
    codex_7d_reset_at: FIXED_ISO,
    priority: 10,
    concurrency_active: 1,
    concurrency: 10,
    effective_concurrency: 10,
    health_metrics: {
      rpm_1m: 12,
      ttft_ms: 420,
      error_rate: 0.01,
      samples: 50,
      overload_count: 0,
      overload_streak: 0,
      effective_concurrency: 10,
    },
    rate_multiplier: '1.0',
    proxy_id: 20,
    proxy_name: 'jp-edge-01',
    group_ids: [1],
    expires_at: null,
    rate_limit_reset_at: null,
    auto_pause_on_expired: true,
    error_message: null,
    local_usage: {
      requests: 320,
      total_tokens: 1_250_000,
      real_tokens: 450_000,
      cache_read_tokens: 800_000,
      total_cost: '18.42',
    },
    ...overrides,
  };
}

export function createApiKeyItem(overrides: Partial<ApiKeyItem> = {}): ApiKeyItem {
  return {
    id: 300,
    name: 'codex-laptop',
    masked_key: 'sk-abcd12…9999',
    status: 'active',
    user_id: 2,
    user_email: 'alice@example.com',
    username: 'Alice Member',
    team_id: 10,
    team_name: 'Platform SRE',
    group_id: 1,
    group_name: 'Default Pool',
    rate_multiplier: '1.0',
    quota_limit: null,
    quota_used: '25.00',
    rate_limit_5h: null,
    rate_limit_1d: '50.00',
    rate_limit_7d: '200.00',
    usage_5h: '5.00',
    usage_1d: '12.00',
    usage_7d: '64.00',
    last_used_at: FIXED_ISO,
    expires_at: null,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createGroupItem(overrides: Partial<GroupItem> = {}): GroupItem {
  return {
    id: 1,
    name: 'Default Pool',
    description: 'Primary OpenAI Codex pool',
    status: 'active',
    sort_order: 1,
    rate_multiplier: '1.0',
    peak_rate_enabled: false,
    peak_start: null,
    peak_end: null,
    peak_rate_multiplier: '1.0',
    rpm_limit: null,
    long_context_pricing_enabled: false,
    model_allowlist: { enabled: false, models: [] },
    allow_image_generation: false,
    allow_alpha_search: false,
    allow_messages_dispatch: false,
    force_openai_fast: false,
    force_openai_ultrafast: false,
    free_openai_fast: false,
    require_oauth_only: true,
    account_count: 3,
    account_ids: [100],
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createProxyItem(overrides: Partial<ProxyItem> = {}): ProxyItem {
  return {
    id: 20,
    name: 'jp-edge-01',
    protocol: 'socks5',
    host: 'jp-edge.example.com',
    port: 1080,
    username: 'proxyuser',
    has_password: true,
    status: 'active',
    max_accounts: 5,
    expires_at: null,
    expiry_warn_days: 7,
    fallback_mode: 'none',
    backup_proxy_id: null,
    account_count: 2,
    over_capacity_warning: false,
    last_exit_ip: '203.0.113.10',
    last_geo: 'JP · Tokyo',
    last_latency_ms: 85,
    last_quality_grade: 'A',
    last_quality_score: 96,
    last_checked_at: FIXED_ISO,
    ...overrides,
  };
}

export function createAdminUserItem(overrides: Partial<AdminUserItem> = {}): AdminUserItem {
  return {
    id: 2,
    email: 'alice@example.com',
    username: 'Alice Member',
    role: 'member',
    status: 'active',
    team_id: 10,
    team_name: 'Platform SRE',
    team_role: 'member',
    join_status: 'active',
    concurrency_limit: 5,
    rpm_limit: 60,
    quota_limit_5h: '50.00',
    quota_limit_1d: '100.00',
    quota_limit_7d: '500.00',
    quota_limit_total: null,
    usage_5h: '12.50',
    usage_1d: '25.00',
    usage_7d: '120.00',
    usage_total: '450.00',
    notes: '',
    last_active_at: FIXED_ISO,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createUsageLogItem(overrides: Partial<UsageLogItem> = {}): UsageLogItem {
  return {
    id: '1001',
    request_id: 'req-abc-1001',
    user_id: 2,
    user_email: 'alice@example.com',
    username: 'Alice Member',
    team_id: 10,
    api_key_id: 300,
    api_key_name: 'codex-laptop',
    account_id: 100,
    account_name: 'openai-oauth-01',
    group_id: 1,
    group_name: 'Default Pool',
    model: 'gpt-5.3-codex',
    endpoint: '/v1/responses',
    stream: true,
    input_tokens: 1200,
    output_tokens: 450,
    cache_read_tokens: 600,
    total_tokens: 2250,
    actual_cost: '0.0145',
    duration_ms: 1850,
    first_token_ms: 380,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createErrorLogItem(overrides: Partial<ErrorLogItem> = {}): ErrorLogItem {
  return {
    id: '2001',
    request_id: 'req-err-2001',
    user_id: 2,
    user_email: 'alice@example.com',
    username: 'Alice Member',
    api_key_id: 300,
    api_key_name: 'codex-laptop',
    account_id: 100,
    proxy_id: 20,
    model: 'gpt-5.3-codex',
    endpoint: '/v1/responses',
    status_code: 429,
    upstream_status_code: 429,
    error_phase: 'upstream',
    error_category: 'rate_limit',
    category: 'rate_limit',
    user_safe_message: 'Upstream account rate limited, please retry shortly',
    message: 'Upstream account rate limited, please retry shortly',
    duration_ms: 320,
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createAuditLogItem(overrides: Partial<AuditLogItem> = {}): AuditLogItem {
  return {
    id: 5001,
    actor_user_id: 1,
    actor_email: 'admin@example.com',
    action: 'update_settings',
    target_type: 'runtime_settings',
    target_id: 'global',
    detail: { log_level: 'info' },
    client_ip: '203.0.113.5',
    created_at: FIXED_ISO,
    ...overrides,
  };
}

export function createTeamMemberItem(overrides: Partial<TeamMemberItem> = {}): TeamMemberItem {
  return {
    user_id: 2,
    email: 'alice@example.com',
    username: 'Alice Member',
    role: 'member',
    status: 'active',
    team_role: 'member',
    join_status: 'active',
    concurrency_limit: 5,
    quota_limit_5h: '50.00',
    quota_limit_1d: '100.00',
    quota_limit_7d: '500.00',
    usage_5h: '12.50',
    usage_1d: '25.00',
    usage_7d: '120.00',
    usage_total: '450.00',
    key_count: 2,
    last_active_at: FIXED_ISO,
    joined_at: FIXED_ISO,
    ...overrides,
  };
}

export function createTeamOverview(
  overrides: Partial<TeamOverviewResponse> = {},
): TeamOverviewResponse {
  return {
    team: {
      id: 10,
      name: 'Platform SRE',
      slug: 'platform-sre',
      description: 'Core infrastructure team',
      join_policy: 'open',
    },
    readonly: true,
    member_count: 8,
    last_24h: {
      requests: 420,
      errors: 3,
      total_tokens: 1_500_000,
      real_tokens: 600_000,
      actual_cost: '24.80',
    },
    ...overrides,
  };
}

export function createTeamPoolItem(overrides: Partial<TeamPoolItem> = {}): TeamPoolItem {
  return {
    group_id: 1,
    group_name: 'Default Pool',
    rate_multiplier: '1.0',
    nodes: [
      {
        alias: 'Node #1',
        runtime_status: 'active',
        sort_tier: 0,
        reason: null,
        usage_5h_percent: 24,
        usage_7d_percent: 42,
        concurrency_active: 1,
        concurrency_limit: 10,
      },
    ],
    ...overrides,
  };
}

export function createPublicSettings(overrides: Partial<PublicSettings> = {}): PublicSettings {
  return {
    site_name: 'APICloud',
    public_status_enabled: true,
    registration_enabled: true,
    allowed_email_domains: ['example.com'],
    curated_monitor_models: ['gpt-5.3-codex', 'gpt-5.4'],
    ...overrides,
  };
}

export function createChannelMonitorResponse(
  overrides: Partial<ChannelMonitorResponse> = {},
): ChannelMonitorResponse {
  const slots: ChannelMonitorSlot[] = [
    {
      ts: FIXED_ISO,
      state: 'active',
      score: 100,
      requests: 45,
      errors: 0,
      success_rate: 1,
      ttft_p50_ms: 360,
      ttft_avg_ms: 390,
    },
    {
      ts: '2026-04-01T08:05:00.000Z',
      state: 'empty',
      score: null,
      requests: 0,
      errors: 0,
      success_rate: 0,
      ttft_p50_ms: null,
      ttft_avg_ms: null,
    },
  ];
  return {
    range: '3h',
    observed_at: FIXED_ISO,
    ttft_metric_kind: 'percentile',
    kpis: {
      success_rate: 0.992,
      error_rate: 0.008,
      ttft_p50_ms: 360,
      ttft_avg_ms: 390,
      tokens_per_sec: 72.5,
      tpm: 12000,
      cache_rate: 0.65,
      cache_read_tokens: 78000,
      rpm: 15,
      request_count: 125,
      success_count: 124,
      error_count: 1,
    },
    models: [
      {
        model: 'gpt-5.3-codex',
        requests: 125,
        success_count: 124,
        error_count: 1,
        success_rate: 0.992,
        error_rate: 0.008,
        ttft_p50_ms: 360,
        ttft_p90_ms: 680,
        ttft_avg_ms: 390,
        tokens_per_sec: 72.5,
        cache_rate: 0.65,
        cache_read_tokens: 78000,
        rpm: 15,
        timeline: slots,
      },
    ],
    pricing: [
      {
        model: 'gpt-5.3-codex',
        input_per_1m: 1.5,
        output_per_1m: 6.0,
        cache_read_per_1m: 0.375,
        cache_write_per_1m: 0,
      },
    ],
    errors: [],
    ...overrides,
  };
}

export const fixtures = {
  adminUser: createAdminUser(),
  memberUser: createMemberUser(),
  onboardingMemberUser: createOnboardingMemberUser(),
  tlUser: createTlUser(),
  adminUserItem: createAdminUserItem(),
  team: createTeamItem(),
  teamMember: createTeamMemberItem(),
  teamOverview: createTeamOverview(),
  teamPool: createTeamPoolItem(),
  account: createAccountItem(),
  apiKey: createApiKeyItem(),
  group: createGroupItem(),
  proxy: createProxyItem(),
  usageLog: createUsageLogItem(),
  errorLog: createErrorLogItem(),
  auditLog: createAuditLogItem(),
  publicSettings: createPublicSettings(),
  channelMonitor: createChannelMonitorResponse(),
};
