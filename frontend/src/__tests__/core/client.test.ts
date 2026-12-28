import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ApiError,
  ERROR_CODE_ZH,
  PERMISSION_CHANGED_403_CODES,
  SESSION_INVALID_401_CODES,
  TOKEN_STORAGE_KEY,
  apiFetch,
  clearPrivateSnapshots,
  getStoredToken,
  getTokenFingerprint,
  isSessionInvalidError,
  loadMatchingAuthSnapshot,
  loadSnapshot,
  loadSnapshotWithMeta,
  registerPermissionChangedHandler,
  registerUnauthorizedHandler,
  removeSnapshot,
  resetApiClientStateForTest,
  saveMatchingAuthSnapshot,
  saveSnapshot,
  setStoredToken,
  shouldRetryQuery,
} from '../../api/client';
import {
  type MockFetchContext,
  apiErrorResponse,
  createAdminUser,
  createMemberUser,
  htmlResponse,
  installFetchMock,
  jsonResponse,
} from '../../test/testUtils';

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('api/client: ApiError, session classification & query retry', () => {
  it('constructs ApiError with full metadata', () => {
    const details = { error: { code: 'RATE_LIMITED', message: 'slow' } };
    const err = new ApiError(429, 'RATE_LIMITED', '限流', details, 30);
    expect(err).toBeInstanceOf(Error);
    expect(err).toBeInstanceOf(ApiError);
    expect(err.status).toBe(429);
    expect(err.code).toBe('RATE_LIMITED');
    expect(err.message).toBe('限流');
    expect(err.details).toEqual(details);
    expect(err.retryAfterSec).toBe(30);
  });

  it('classifies session-invalid errors accurately (MC/DC on status & code)', () => {
    for (const code of SESSION_INVALID_401_CODES) {
      expect(isSessionInvalidError(new ApiError(401, code, 'unauth'))).toBe(true);
      // Same code on non-401 must not trigger session invalidation
      expect(isSessionInvalidError(new ApiError(400, code, 'bad req'))).toBe(false);
    }
    expect(isSessionInvalidError(new ApiError(401, 'INVALID_CREDENTIALS', 'wrong pwd'))).toBe(
      false,
    );
    expect(isSessionInvalidError(new ApiError(403, 'USER_DISABLED', 'disabled'))).toBe(true);
    expect(isSessionInvalidError(new ApiError(403, 'ADMIN_INACTIVE', 'admin inactive'))).toBe(true);
    expect(isSessionInvalidError(new ApiError(403, 'ADMIN_REQUIRED', 'forbidden'))).toBe(false);
    expect(isSessionInvalidError(new ApiError(400, 'USER_DISABLED', 'target disabled'))).toBe(
      false,
    );
    expect(isSessionInvalidError(new ApiError(409, 'USER_DISABLED', 'target disabled'))).toBe(
      false,
    );
    expect(isSessionInvalidError(new Error('network'))).toBe(false);
    expect(isSessionInvalidError(null)).toBe(false);
    expect(isSessionInvalidError('401')).toBe(false);
  });

  it('retries only transient network / 5xx errors once and never retries any 4xx', () => {
    for (const status of [400, 401, 403, 404, 408, 409, 422, 429, 499]) {
      expect(shouldRetryQuery(0, new ApiError(status, `HTTP_${status}`, 'client'))).toBe(false);
      expect(shouldRetryQuery(1, new ApiError(status, `HTTP_${status}`, 'client'))).toBe(false);
    }
    for (const status of [500, 502, 503, 504]) {
      expect(shouldRetryQuery(0, new ApiError(status, `HTTP_${status}`, 'server'))).toBe(true);
      expect(shouldRetryQuery(1, new ApiError(status, `HTTP_${status}`, 'server'))).toBe(false);
    }
    // Non-ApiError or <400 ApiError follows failureCount < 1
    expect(shouldRetryQuery(0, new TypeError('Failed to fetch'))).toBe(true);
    expect(shouldRetryQuery(1, new TypeError('Failed to fetch'))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError(399, 'ODD', 'odd'))).toBe(true);
  });

  it('contains non-empty Chinese translations for all ERROR_CODE_ZH entries including TEAM_CHANGED_CONCURRENTLY', () => {
    const keys = Object.keys(ERROR_CODE_ZH);
    expect(keys.length).toBeGreaterThanOrEqual(120);
    expect(ERROR_CODE_ZH.TEAM_CHANGED_CONCURRENTLY).toContain('团队归属');
    expect(ERROR_CODE_ZH.INVALID_RESPONSE_FORMAT).toContain('响应格式');
    expect(ERROR_CODE_ZH.CORRUPTED_IP_ACL).toContain('黑白名单');
    for (const deadCode of [
      'BOUND_PROXY_UNAVAILABLE',
      'FORBIDDEN_PROXY_HOST',
      'FORBIDDEN_UPSTREAM_URL',
      'INVALID_CREDENTIALS_AUTH',
      'INVALID_CREDENTIALS_LOGIN',
      'INVALID_PATH',
      'INVALID_QUERY',
      'PASSWORD_CONCURRENT_CHANGE',
      'PASSWORD_RATE_LIMITED',
      'PROXY_HOST_DNS_TIMEOUT',
      'PROXY_HOST_UNRESOLVABLE',
    ]) {
      expect(deadCode in ERROR_CODE_ZH, `dead error code ${deadCode} must be removed`).toBe(false);
    }
    for (const newCode of [
      'AMOUNT_OVERFLOW',
      'INVALID_ID_LIST',
      'INVALID_SLUG',
      'INVALID_STICKY_TTFT',
      'INVALID_STICKY_ERROR_RATE',
      'INVALID_CODEX_POLICY',
      'INVALID_PURPOSE',
      'KEY_LOOKUP_RATE_LIMITED',
      'INVALID_API_KEY',
      'OAUTH_EXCHANGE_FAILED',
      'OAUTH_EXCHANGE_TIMEOUT',
      'OAUTH_EXCHANGE_TRANSPORT_ERROR',
      'OAUTH_ID_TOKEN_EXPIRED',
      'OAUTH_REFRESH_REJECTED',
      'OAUTH_REFRESH_TRANSIENT',
      'WHAM_USAGE_TIMEOUT',
      'WHAM_USAGE_TRANSPORT_ERROR',
      'WHAM_USAGE_HTTP_ERROR',
      'SUBSCRIPTIONS_TIMEOUT',
      'SUBSCRIPTIONS_TRANSPORT_ERROR',
      'INVALID_OAUTH_ENDPOINT',
      'FORBIDDEN_OAUTH_ENDPOINT',
      'IP_BLOCKED',
      'IP_NOT_ALLOWED',
      'API_KEY_INACTIVE',
      'API_KEY_EXPIRED',
      'GROUP_DISABLED',
      'TEAM_INACTIVE',
      'GROUP_NOT_PERMITTED',
    ]) {
      expect(ERROR_CODE_ZH[newCode], `missing ERROR_CODE_ZH.${newCode}`).toBeTruthy();
    }
    // FE-10: all 10 control-plane error codes must have Chinese mappings
    for (const code of [
      'ADMIN_INACTIVE',
      'AUTH_REQUIRED',
      'INVALID_AUTH_SCHEME',
      'INVALID_TOKEN',
      'DATABASE_ERROR',
      'REDIS_ERROR',
      'INTERNAL_ERROR',
      'NOT_FOUND',
      'INVALID_CONTENT_TYPE',
      'PAYLOAD_TOO_LARGE',
      'UPSTREAM_PROXY_INVALID',
      'UPSTREAM_BODY_READ_ERROR',
      'UPSTREAM_BODY_TOO_LARGE',
      'UPSTREAM_BODY_READ_TIMEOUT',
      'CORRUPTED_IP_ACL',
    ]) {
      expect(ERROR_CODE_ZH[code], `missing ERROR_CODE_ZH.${code}`).toBeTruthy();
    }
    for (const key of keys) {
      expect(ERROR_CODE_ZH[key].trim().length).toBeGreaterThan(0);
    }
  });
});

describe('api/client: token storage & fingerprint', () => {
  it('reads, writes, clears tokens and computes fingerprints safely', () => {
    expect(getStoredToken()).toBeNull();
    expect(getTokenFingerprint()).toBeNull();
    expect(getTokenFingerprint('')).toBeNull();
    expect(getTokenFingerprint('   ')).toBeNull();

    const tok = 'header.payload.signature1234567890';
    setStoredToken(tok);
    expect(getStoredToken()).toBe(tok);
    expect(localStorage.getItem(TOKEN_STORAGE_KEY)).toBe(tok);
    expect(getTokenFingerprint()).toBe(`${tok.length}:${tok.slice(-16)}`);
    expect(getTokenFingerprint(`  ${tok}  `)).toBe(`${tok.length}:${tok.slice(-16)}`);

    setStoredToken(null);
    expect(getStoredToken()).toBeNull();
    expect(getTokenFingerprint()).toBeNull();
  });

  it('degrades gracefully when localStorage throws in restricted browsing modes', () => {
    const brokenStorage = {
      get length() {
        throw new Error('denied');
      },
      key: () => {
        throw new Error('denied');
      },
      getItem: () => {
        throw new Error('denied');
      },
      setItem: () => {
        throw new Error('quota');
      },
      removeItem: () => {
        throw new Error('denied');
      },
      clear: () => {
        throw new Error('denied');
      },
    };
    vi.stubGlobal('localStorage', brokenStorage);

    expect(getStoredToken()).toBeNull();
    expect(() => setStoredToken('abc')).not.toThrow();
    expect(() => setStoredToken(null)).not.toThrow();
    expect(() => saveSnapshot('k', { a: 1 })).not.toThrow();
    expect(() => removeSnapshot('k')).not.toThrow();
    expect(loadSnapshotWithMeta('k')).toBeUndefined();
    expect(() => clearPrivateSnapshots()).not.toThrow();
    expect(loadMatchingAuthSnapshot()).toBeUndefined();
  });
});

describe('api/client: apiFetch HTTP methods, headers, body & response formats', () => {
  it('dispatches GET/POST/PUT/PATCH/DELETE with correct headers, Bearer token & skipAuth', async () => {
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/items',
        handler: ({ searchParams }: MockFetchContext) => ({ range: searchParams.get('range') }),
      },
      {
        method: 'POST',
        path: '/api/v1/items',
        handler: ({ json }: MockFetchContext) => ({ created: json() }),
      },
      {
        method: 'PUT',
        path: '/api/v1/items/1',
        handler: ({ json }: MockFetchContext) => ({ updated: json() }),
      },
      {
        method: 'PATCH',
        path: '/api/v1/items/1',
        handler: ({ json }: MockFetchContext) => ({ patched: json() }),
      },
      { method: 'DELETE', path: '/api/v1/items/1', handler: () => new Response(null, { status: 204 }) },
      { method: 'POST', path: '/api/v1/upload', handler: () => ({ uploaded: true }) },
      { method: 'GET', path: '/api/v1/public', handler: () => ({ pub: true }) },
    ]);

    setStoredToken('tok-abc-1234567890');

    // GET without body: no Content-Type auto-injected, Authorization attached
    const getRes = await apiFetch<{ range: string }>('/api/v1/items?range=all');
    expect(getRes).toEqual({ range: 'all' });
    const getCall = router.lastCall('/api/v1/items', 'GET')!;
    expect(getCall.headers.get('authorization')).toBe('Bearer tok-abc-1234567890');
    expect(getCall.headers.get('content-type')).toBeNull();

    // POST with JSON body: auto-injects application/json
    const postRes = await apiFetch<{ created: { name: string } }>('/api/v1/items', {
      method: 'POST',
      body: JSON.stringify({ name: 'alpha' }),
    });
    expect(postRes).toEqual({ created: { name: 'alpha' } });
    expect(router.lastCall('/api/v1/items', 'POST')!.headers.get('content-type')).toBe(
      'application/json',
    );

    // PUT with custom Content-Type: preserves caller header
    const putRes = await apiFetch<{ updated: { a: number } }>('/api/v1/items/1', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/merge-patch+json' },
      body: JSON.stringify({ a: 2 }),
    });
    expect(putRes).toEqual({ updated: { a: 2 } });
    expect(router.lastCall('/api/v1/items/1', 'PUT')!.headers.get('content-type')).toBe(
      'application/merge-patch+json',
    );

    // PATCH
    const patchRes = await apiFetch<{ patched: { b: boolean } }>('/api/v1/items/1', {
      method: 'PATCH',
      body: JSON.stringify({ b: true }),
    });
    expect(patchRes).toEqual({ patched: { b: true } });

    // DELETE 204 No Content
    const delRes = await apiFetch<unknown>('/api/v1/items/1', { method: 'DELETE' });
    expect(delRes).toBe('');

    // FormData body: must NOT force application/json Content-Type
    const fd = new FormData();
    fd.append('file', 'hello');
    await apiFetch('/api/v1/upload', { method: 'POST', body: fd });
    expect(router.lastCall('/api/v1/upload', 'POST')!.headers.get('content-type')).toBeNull();

    // skipAuth omits Authorization header
    await apiFetch('/api/v1/public', { skipAuth: true });
    expect(router.lastCall('/api/v1/public', 'GET')!.headers.get('authorization')).toBeNull();
  });

  it('rejects 200 OK with HTML, empty JSON, or truncated JSON as 502 INVALID_RESPONSE_FORMAT (R2-094)', async () => {
    installFetchMock([
      { method: 'GET', path: '/api/v1/html200', handler: () => htmlResponse('<html>login</html>', 200) },
      {
        method: 'GET',
        path: '/api/v1/empty-json',
        handler: () =>
          new Response('   ', {
            status: 200,
            headers: { 'content-type': 'Application/JSON; charset=utf-8' },
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/truncated-json',
        handler: () =>
          new Response('{"partial": ', {
            status: 200,
            headers: { 'content-type': 'application/json' },
          }),
      },
    ]);

    await expect(apiFetch('/api/v1/html200')).rejects.toMatchObject({
      status: 502,
      code: 'INVALID_RESPONSE_FORMAT',
      message: ERROR_CODE_ZH.INVALID_RESPONSE_FORMAT,
    });
    await expect(apiFetch('/api/v1/empty-json')).rejects.toMatchObject({
      status: 502,
      code: 'INVALID_RESPONSE_FORMAT',
    });
    await expect(apiFetch('/api/v1/truncated-json')).rejects.toMatchObject({
      status: 502,
      code: 'INVALID_RESPONSE_FORMAT',
    });
  });

  it('handles non-JSON error responses (HTML stripping, script/style removal, 200-char truncation & blank fallback)', async () => {
    const longBody = `<html><head><style>.x{color:red}</style><script>alert(1)</script></head><body>${'BadGateway '.repeat(35)}</body></html>`;
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValueOnce(
          new Response(longBody, {
            status: 502,
            statusText: 'Bad Gateway',
            headers: { 'content-type': 'text/html' },
          }),
        )
        .mockResolvedValueOnce(
          new Response('<style>body{}</style><script>x()</script>   <div></div>', {
            status: 503,
            statusText: 'Service Unavailable',
            headers: { 'content-type': 'text/html' },
          }),
        )
        .mockResolvedValueOnce(
          new Response('   ', {
            status: 504,
            statusText: '',
            headers: { 'content-type': 'text/plain' },
          }),
        )
        // Non-JSON where res.text() rejects -> caught to '' -> falls back to statusText / HTTP status
        .mockResolvedValueOnce({
          ok: false,
          status: 500,
          statusText: '',
          headers: new Headers({ 'content-type': 'text/plain' }),
          text: () => Promise.reject(new Error('stream broken')),
        } as unknown as Response),
    );

    await expect(apiFetch('/api/v1/a')).rejects.toSatisfy((err: ApiError) => {
      return (
        err.status === 502 &&
        err.code === 'HTTP_502' &&
        !err.message.includes('<') &&
        !err.message.includes('alert') &&
        !err.message.includes('color:red') &&
        err.message.endsWith('…') &&
        err.message.length === 201
      );
    });

    await expect(apiFetch('/api/v1/b')).rejects.toMatchObject({
      status: 503,
      code: 'HTTP_503',
      message: 'Service Unavailable',
    });

    await expect(apiFetch('/api/v1/c')).rejects.toMatchObject({
      status: 504,
      code: 'HTTP_504',
      message: 'HTTP 504',
    });

    await expect(apiFetch('/api/v1/d')).rejects.toMatchObject({
      status: 500,
      code: 'HTTP_500',
      message: 'HTTP 500',
    });
  });

  it('strips malformed script/style end tags (e.g. </script >, </style\\t>) without regex bypasses', async () => {
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValueOnce(
          new Response(
            '<html><head><STYLE>body{display:none}</STYLE \t></head><body><ScRiPt>alert("xss")</ScRiPt   ><noscript>hidden</noscript><h1>502 Bad Gateway</h1></body></html>',
            {
              status: 502,
              statusText: 'Bad Gateway',
              headers: { 'content-type': 'text/html' },
            },
          ),
        )
        .mockResolvedValueOnce(
          new Response('<script>unclosed_secret_payload()', {
            status: 503,
            statusText: 'Service Unavailable',
            headers: { 'content-type': 'text/html' },
          }),
        )
        .mockResolvedValueOnce(
          new Response('upstream error: latency < 5s && retries > 0', {
            status: 500,
            statusText: 'Internal Server Error',
            headers: { 'content-type': 'text/plain' },
          }),
        ),
    );

    await expect(apiFetch('/api/v1/xss-end-tag')).rejects.toMatchObject({
      status: 502,
      code: 'HTTP_502',
      message: '502 Bad Gateway',
    });

    await expect(apiFetch('/api/v1/unclosed-script')).rejects.toMatchObject({
      status: 503,
      code: 'HTTP_503',
      message: 'Service Unavailable',
    });

    await expect(apiFetch('/api/v1/plain-angles')).rejects.toMatchObject({
      status: 500,
      code: 'HTTP_500',
      message: 'upstream error: latency < 5s && retries > 0',
    });
  });

  it('falls back safely without throwing when DOMParser is unavailable', async () => {
    const originalDomParser = globalThis.DOMParser;
    vi.stubGlobal('DOMParser', undefined);
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValueOnce(
          new Response('<html><body><script>evil()</script><h1>Bad Gateway</h1></body></html>', {
            status: 502,
            statusText: 'Bad Gateway',
            headers: { 'content-type': 'text/html' },
          }),
        )
        .mockResolvedValueOnce(
          new Response('<html><body>no status text</body></html>', {
            status: 503,
            statusText: '',
            headers: { 'content-type': 'text/html' },
          }),
        ),
    );

    try {
      await expect(apiFetch('/api/v1/no-domparser-1')).rejects.toMatchObject({
        status: 502,
        code: 'HTTP_502',
        message: 'Bad Gateway',
      });

      await expect(apiFetch('/api/v1/no-domparser-2')).rejects.toMatchObject({
        status: 503,
        code: 'HTTP_503',
        message: 'HTTP 503',
      });
    } finally {
      vi.stubGlobal('DOMParser', originalDomParser);
    }
  });

  it('maps JSON error codes, special status overrides, flat error objects, and Retry-After headers', async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-06-01T12:00:00.000Z'));

    installFetchMock([
      {
        method: 'POST',
        path: '/api/v1/err/team-concurrent',
        handler: () => apiErrorResponse(409, 'TEAM_CHANGED_CONCURRENTLY', 'raw msg'),
      },
      {
        method: 'POST',
        path: '/api/v1/err/target-disabled-400',
        handler: () => apiErrorResponse(400, 'USER_DISABLED', 'raw'),
      },
      {
        method: 'POST',
        path: '/api/v1/err/target-disabled-409',
        handler: () => apiErrorResponse(409, 'USER_DISABLED', 'raw'),
      },
      {
        method: 'POST',
        path: '/api/v1/err/invalid-creds',
        handler: () => apiErrorResponse(401, 'INVALID_CREDENTIALS', 'bad login'),
      },
      {
        method: 'GET',
        path: '/api/v1/err/flat-unknown',
        handler: () => jsonResponse({ code: 'CUSTOM_UNKNOWN_CODE', message: 'Detailed backend hint' }, 422),
      },
      {
        method: 'GET',
        path: '/api/v1/err/blank-obj-msg',
        handler: () =>
          new Response(JSON.stringify({ error: { code: 'UNKNOWN_X', message: '   ' } }), {
            status: 418,
            statusText: "I'm a teapot",
            headers: { 'content-type': 'application/json' },
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/no-statustext',
        handler: () =>
          new Response(JSON.stringify({ error: { code: 'UNKNOWN_Y' } }), {
            status: 500,
            statusText: '',
            headers: { 'content-type': 'application/json' },
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-int',
        handler: () =>
          apiErrorResponse(429, 'LOGIN_RATE_LIMITED', 'too fast', { 'retry-after': '15' }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-zero',
        handler: () =>
          apiErrorResponse(429, 'LOGIN_RATE_LIMITED', 'too fast', { 'retry-after': '0' }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-httpdate-future',
        handler: () =>
          apiErrorResponse(429, 'OTP_RATE_LIMITED', 'slow', {
            'retry-after': 'Mon, 01 Jun 2026 12:00:25 GMT',
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-httpdate-past',
        handler: () =>
          apiErrorResponse(503, 'HTTP_503', 'maintenance', {
            'retry-after': 'Mon, 01 Jun 2026 11:59:00 GMT',
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-invalid',
        handler: () =>
          apiErrorResponse(429, 'OTP_RATE_LIMITED', 'slow', {
            'retry-after': 'not-a-number-or-date',
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/retry-overflow',
        handler: () =>
          apiErrorResponse(429, 'OTP_RATE_LIMITED', 'slow', {
            'retry-after': '9'.repeat(400),
          }),
      },
      {
        method: 'GET',
        path: '/api/v1/err/bad-json-500',
        handler: () =>
          new Response('{broken json error text', {
            status: 500,
            headers: { 'content-type': 'application/json' },
          }),
      },
    ]);

    await expect(apiFetch('/api/v1/err/team-concurrent', { method: 'POST' })).rejects.toMatchObject({
      status: 409,
      code: 'TEAM_CHANGED_CONCURRENTLY',
      message: ERROR_CODE_ZH.TEAM_CHANGED_CONCURRENTLY,
    });
    await expect(apiFetch('/api/v1/err/target-disabled-400', { method: 'POST' })).rejects.toMatchObject({
      status: 400,
      code: 'USER_DISABLED',
      message: '目标用户处于已停用状态，无法执行此操作',
    });
    await expect(apiFetch('/api/v1/err/target-disabled-409', { method: 'POST' })).rejects.toMatchObject({
      status: 409,
      code: 'USER_DISABLED',
      message: '目标用户处于已停用状态，无法执行此操作',
    });
    await expect(apiFetch('/api/v1/err/invalid-creds', { method: 'POST' })).rejects.toMatchObject({
      status: 401,
      code: 'INVALID_CREDENTIALS',
      message: '邮箱或密码不正确',
    });
    await expect(apiFetch('/api/v1/err/flat-unknown')).rejects.toMatchObject({
      status: 422,
      code: 'CUSTOM_UNKNOWN_CODE',
      message: 'Detailed backend hint',
    });
    await expect(apiFetch('/api/v1/err/blank-obj-msg')).rejects.toMatchObject({
      status: 418,
      code: 'UNKNOWN_X',
      message: "I'm a teapot",
    });
    await expect(apiFetch('/api/v1/err/no-statustext')).rejects.toMatchObject({
      status: 500,
      code: 'UNKNOWN_Y',
      message: 'HTTP 500',
    });
    await expect(apiFetch('/api/v1/err/retry-int')).rejects.toMatchObject({
      status: 429,
      retryAfterSec: 15,
      message: `${ERROR_CODE_ZH.LOGIN_RATE_LIMITED}（约 15 秒后可重试）`,
    });
    await expect(apiFetch('/api/v1/err/retry-zero')).rejects.toMatchObject({
      status: 429,
      retryAfterSec: 0,
      message: ERROR_CODE_ZH.LOGIN_RATE_LIMITED,
    });
    await expect(apiFetch('/api/v1/err/retry-httpdate-future')).rejects.toMatchObject({
      status: 429,
      retryAfterSec: 25,
      message: `${ERROR_CODE_ZH.OTP_RATE_LIMITED}（约 25 秒后可重试）`,
    });
    await expect(apiFetch('/api/v1/err/retry-httpdate-past')).rejects.toMatchObject({
      status: 503,
      retryAfterSec: 0,
      message: 'maintenance',
    });
    await expect(apiFetch('/api/v1/err/retry-invalid')).rejects.toMatchObject({
      status: 429,
      retryAfterSec: undefined,
      message: ERROR_CODE_ZH.OTP_RATE_LIMITED,
    });
    await expect(apiFetch('/api/v1/err/retry-overflow')).rejects.toMatchObject({
      status: 429,
      retryAfterSec: undefined,
      message: ERROR_CODE_ZH.OTP_RATE_LIMITED,
    });
    await expect(apiFetch('/api/v1/err/bad-json-500')).rejects.toMatchObject({
      status: 500,
      code: 'HTTP_500',
      message: '{broken json error text',
    });
  });
});

describe('api/client: timeouts, AbortController & network errors', () => {
  it('converts internal timeout during fetch headers into 408 REQUEST_TIMEOUT', async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: unknown, init?: RequestInit) => {
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            reject(init.signal?.reason ?? new DOMException('Aborted', 'AbortError'));
          });
        });
      }),
    );

    const promise = apiFetch('/api/v1/slow-headers', { timeoutMs: 100 });
    const assertion = expect(promise).rejects.toMatchObject({
      status: 408,
      code: 'REQUEST_TIMEOUT',
    });
    await vi.advanceTimersByTimeAsync(120);
    await assertion;
  });

  it('keeps timeout active while streaming response body (R2-094)', async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: unknown, init?: RequestInit) => {
        const fakeRes = {
          ok: true,
          status: 200,
          statusText: 'OK',
          headers: new Headers({ 'content-type': 'application/json' }),
          text: () =>
            new Promise<string>((_resolve, reject) => {
              init?.signal?.addEventListener('abort', () => {
                reject(init.signal?.reason ?? new DOMException('Aborted', 'AbortError'));
              });
            }),
        } as unknown as Response;
        return Promise.resolve(fakeRes);
      }),
    );

    const promise = apiFetch('/api/v1/slow-body', { timeoutMs: 80 });
    const assertion = expect(promise).rejects.toMatchObject({
      status: 408,
      code: 'REQUEST_TIMEOUT',
    });
    await vi.advanceTimersByTimeAsync(100);
    await assertion;
  });

  it('propagates caller AbortController abort (both pre-aborted & mid-flight) without converting to 408', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: unknown, init?: RequestInit) => {
        if (init?.signal?.aborted) {
          return Promise.reject(init.signal.reason ?? new DOMException('Aborted', 'AbortError'));
        }
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            reject(init.signal?.reason ?? new DOMException('Aborted', 'AbortError'));
          });
        });
      }),
    );

    // Pre-aborted signal
    const preAc = new AbortController();
    preAc.abort(new Error('USER_PRE_ABORT'));
    await expect(
      apiFetch('/api/v1/pre-abort', { signal: preAc.signal, timeoutMs: 0 }),
    ).rejects.toThrow('USER_PRE_ABORT');

    // Mid-flight abort
    const midAc = new AbortController();
    const pending = apiFetch('/api/v1/mid-abort', { signal: midAc.signal, timeoutMs: 5000 });
    midAc.abort(new Error('USER_MID_ABORT'));
    await expect(pending).rejects.toThrow('USER_MID_ABORT');
  });

  it('propagates raw network TypeError without wrapping', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('Failed to fetch')));
    await expect(apiFetch('/api/v1/offline')).rejects.toThrow('Failed to fetch');
  });
});

describe('api/client: 401 unauthorized & 403 permission-changed handlers', () => {
  it('deduplicates concurrent 401 handler triggers within 50ms, resets on new token, and ignores stale 401s (F-050)', async () => {
    vi.useFakeTimers();
    const on401 = vi.fn();
    registerUnauthorizedHandler(on401);

    // Case 1: Stale 401 from tokenA arrives after tokenB was saved -> must NOT clear tokenB or fire handler
    setStoredToken('token-A-1234567890');
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        setStoredToken('token-B-9876543210');
        return apiErrorResponse(401, 'INVALID_TOKEN', 'old expired');
      }),
    );
    await expect(apiFetch('/api/v1/me/dashboard')).rejects.toMatchObject({ status: 401 });
    expect(getStoredToken()).toBe('token-B-9876543210');
    expect(on401).not.toHaveBeenCalled();

    // Case 2: Active session 401 clears token & fires handler once even if triggered twice in 50ms
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => apiErrorResponse(401, 'AUTH_REQUIRED', 'expired')),
    );
    await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({ status: 401 });
    expect(getStoredToken()).toBeNull();
    expect(on401).toHaveBeenCalledTimes(1);

    // Even if token is somehow restored via raw localStorage (bypassing setStoredToken), 50ms guard suppresses duplicate
    localStorage.setItem(TOKEN_STORAGE_KEY, 'token-C-raw');
    await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({ status: 401 });
    expect(on401).toHaveBeenCalledTimes(1);

    // After 50ms cooldown, handler can fire again
    await vi.advanceTimersByTimeAsync(60);
    setStoredToken('token-D-fresh');
    await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({ status: 401 });
    expect(on401).toHaveBeenCalledTimes(2);

    // Case 3: 403 USER_DISABLED also invalidates session & fires unauthorized handler
    await vi.advanceTimersByTimeAsync(60);
    setStoredToken('token-E-disabled');
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => apiErrorResponse(403, 'USER_DISABLED', 'disabled')),
    );
    await expect(apiFetch('/api/v1/me/dashboard')).rejects.toMatchObject({
      status: 403,
      code: 'USER_DISABLED',
      message: ERROR_CODE_ZH.USER_DISABLED,
    });
    expect(getStoredToken()).toBeNull();
    expect(on401).toHaveBeenCalledTimes(3);

    // Case 4: skipAuth 401 must NOT clear token or fire handler
    setStoredToken('token-F-keep');
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => apiErrorResponse(401, 'AUTH_REQUIRED', 'unauth')),
    );
    await expect(apiFetch('/api/v1/public', { skipAuth: true })).rejects.toMatchObject({ status: 401 });
    expect(getStoredToken()).toBe('token-F-keep');
    expect(on401).toHaveBeenCalledTimes(3);
  });

  it('triggers permissionChangedHandler for all PERMISSION_CHANGED_403_CODES without clearing token (R2-156)', async () => {
    const onPerm403 = vi.fn();
    registerPermissionChangedHandler(onPerm403);
    setStoredToken('token-perm-test');

    for (const code of PERMISSION_CHANGED_403_CODES) {
      vi.stubGlobal(
        'fetch',
        vi.fn(async () => apiErrorResponse(403, code, 'denied')),
      );
      await expect(apiFetch('/api/v1/admin/overview')).rejects.toMatchObject({
        status: 403,
        code,
      });
    }
    expect(onPerm403).toHaveBeenCalledTimes(PERMISSION_CHANGED_403_CODES.size);
    expect(getStoredToken()).toBe('token-perm-test');

    // Non-permission 403 (e.g. TEAM_CLOSED) must NOT trigger permissionChangedHandler
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => apiErrorResponse(403, 'TEAM_CLOSED', 'closed')),
    );
    await expect(apiFetch('/api/v1/member/join-team')).rejects.toMatchObject({
      status: 403,
      code: 'TEAM_CLOSED',
    });
    expect(onPerm403).toHaveBeenCalledTimes(PERMISSION_CHANGED_403_CODES.size);
  });
});

describe('api/client: snapshot persistence, validation & self-healing (R2-075, R2-076)', () => {
  it('saves, loads, validates, expires, and self-heals corrupted snapshots', () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-06-01T12:00:00.000Z'));

    // Round-trip
    saveSnapshot('my-data', { count: 42 });
    expect(loadSnapshot<{ count: number }>('my-data')).toEqual({ count: 42 });
    const meta = loadSnapshotWithMeta<{ count: number }>('my-data');
    expect(meta).toEqual({ data: { count: 42 }, ts: Date.now() });

    // Custom validator rejecting payload self-heals
    const rejected = loadSnapshot('my-data', 120_000, (d): d is { count: number } =>
      Boolean(d && (d as { count: number }).count > 100),
    );
    expect(rejected).toBeUndefined();
    expect(localStorage.getItem('apicloud_snap_v1:my-data')).toBeNull();

    // Missing key returns undefined
    expect(loadSnapshot('nonexistent')).toBeUndefined();

    // Corrupted JSON, null data, invalid ts, clock skew >60s, expired >maxAgeMs
    const corruptCases: Array<[string, string]> = [
      ['bad-json', '{not-json'],
      ['null-data', JSON.stringify({ ts: Date.now(), data: null })],
      ['undef-data', JSON.stringify({ ts: Date.now() })],
      ['nan-ts', JSON.stringify({ ts: 'bad', data: { ok: 1 } })],
      ['future-skew', JSON.stringify({ ts: Date.now() + 61_000, data: { ok: 1 } })],
      ['expired', JSON.stringify({ ts: Date.now() - 121_000, data: { ok: 1 } })],
    ];
    for (const [key, raw] of corruptCases) {
      localStorage.setItem(`apicloud_snap_v1:${key}`, raw);
      expect(loadSnapshotWithMeta(key, 120_000)).toBeUndefined();
      expect(localStorage.getItem(`apicloud_snap_v1:${key}`)).toBeNull();
    }

    // Small clock skew <=60s is tolerated
    localStorage.setItem(
      'apicloud_snap_v1:small-skew',
      JSON.stringify({ ts: Date.now() + 30_000, data: { ok: true } }),
    );
    expect(loadSnapshot<{ ok: boolean }>('small-skew')).toEqual({ ok: true });
  });

  it('clearPrivateSnapshots removes private caches while preserving public channel-monitor & non-snapshot keys', () => {
    localStorage.setItem('apicloud_theme_v1', 'dark');
    saveSnapshot('auth-me', { foo: 1 });
    saveSnapshot('member-dashboard', { bar: 2 });
    saveSnapshot('channel-monitor:3h', { range: '3h' });
    saveSnapshot('channel-monitor:24h', { range: '24h' });

    clearPrivateSnapshots();

    expect(localStorage.getItem('apicloud_theme_v1')).toBe('dark');
    expect(loadSnapshot('auth-me')).toBeUndefined();
    expect(loadSnapshot('member-dashboard')).toBeUndefined();
    expect(loadSnapshot('channel-monitor:3h')).toEqual({ range: '3h' });
    expect(loadSnapshot('channel-monitor:24h')).toEqual({ range: '24h' });

    removeSnapshot('channel-monitor:3h');
    expect(loadSnapshot('channel-monitor:3h')).toBeUndefined();
  });

  it('enforces token fingerprint matching & profile schema validation on auth snapshots', () => {
    const admin = createAdminUser();
    const member = createMemberUser();

    // Without token: save does nothing, load returns undefined
    saveMatchingAuthSnapshot(admin);
    expect(loadMatchingAuthSnapshot()).toBeUndefined();

    // ExpectedToken mismatch prevents race overwrite (R2-075)
    setStoredToken('tok-current-1234567890');
    saveMatchingAuthSnapshot(admin, 'tok-stale-0000000000');
    expect(loadMatchingAuthSnapshot()).toBeUndefined();

    // Matching save & load
    saveMatchingAuthSnapshot(admin, 'tok-current-1234567890');
    expect(loadMatchingAuthSnapshot()?.data).toEqual(admin);

    // Switching token invalidates previous fingerprint match
    setStoredToken('tok-other-9999999999');
    expect(loadMatchingAuthSnapshot()).toBeUndefined();

    // Default expectedToken (omitted) saves for current token
    saveMatchingAuthSnapshot(member);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(member);

    // Corrupted profile missing quota self-heals
    localStorage.setItem(
      'apicloud_snap_v1:auth-me',
      JSON.stringify({
        ts: Date.now(),
        data: { tokenFp: getTokenFingerprint(), profile: { id: 1, email: 'x@e.com', role: 'admin', status: 'active' } },
      }),
    );
    expect(loadMatchingAuthSnapshot()).toBeUndefined();
    expect(localStorage.getItem('apicloud_snap_v1:auth-me')).toBeNull();

    // Corrupted non-object snapshot payload & invalid tokenFp/profile types
    localStorage.setItem(
      'apicloud_snap_v1:auth-me',
      JSON.stringify({ ts: Date.now(), data: 'not-an-object' }),
    );
    expect(loadMatchingAuthSnapshot()).toBeUndefined();

    localStorage.setItem(
      'apicloud_snap_v1:auth-me',
      JSON.stringify({ ts: Date.now(), data: { tokenFp: 123, profile: null } }),
    );
    expect(loadMatchingAuthSnapshot()).toBeUndefined();
    expect(localStorage.getItem('apicloud_snap_v1:auth-me')).toBeNull();

    // Defensive catch branch in loadMatchingAuthSnapshot when storage returns non-string token
    const origStorage = globalThis.localStorage;
    vi.stubGlobal('localStorage', {
      ...origStorage,
      getItem: (k: string) => (k === TOKEN_STORAGE_KEY ? (12345 as unknown as string) : null),
      removeItem: vi.fn(),
    });
    expect(loadMatchingAuthSnapshot()).toBeUndefined();
  });

  it('triggers session invalidation and unauthorized handler on 403 ADMIN_INACTIVE (FE-10)', async () => {
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: () => apiErrorResponse(403, 'ADMIN_INACTIVE', 'admin account is not active'),
      },
    ]);
    const onUnauthorized = vi.fn();
    registerUnauthorizedHandler(onUnauthorized);
    setStoredToken('tok-admin-inactive');

    try {
      await expect(apiFetch('/api/v1/admin/overview')).rejects.toMatchObject({
        status: 403,
        code: 'ADMIN_INACTIVE',
        message: ERROR_CODE_ZH.ADMIN_INACTIVE,
      });
      expect(getStoredToken()).toBeNull();
      expect(onUnauthorized).toHaveBeenCalledTimes(1);
    } finally {
      registerUnauthorizedHandler(null);
    }
  });

  it('scopes INVALID_CREDENTIALS login message to 401 only, handles 403 TEAM_DISABLED, and resets pending timer', async () => {
    expect(PERMISSION_CHANGED_403_CODES.has('TEAM_DISABLED')).toBe(true);
    const { router } = installFetchMock([
      {
        method: 'POST',
        path: '/api/v1/admin/accounts',
        handler: () => apiErrorResponse(400, 'INVALID_CREDENTIALS', 'bad creds json'),
      },
      {
        method: 'POST',
        path: '/api/v1/auth/login',
        handler: () => apiErrorResponse(401, 'INVALID_CREDENTIALS', 'wrong login'),
      },
      {
        method: 'GET',
        path: '/api/v1/me/keys',
        handler: () => apiErrorResponse(403, 'TEAM_DISABLED', 'team disabled'),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/ping',
        handler: () => apiErrorResponse(401, 'INVALID_TOKEN', 'expired'),
      },
    ]);

    await expect(apiFetch('/api/v1/admin/accounts', { method: 'POST' })).rejects.toMatchObject({
      status: 400,
      code: 'INVALID_CREDENTIALS',
      message: ERROR_CODE_ZH.INVALID_CREDENTIALS,
    });
    await expect(
      apiFetch('/api/v1/auth/login', { method: 'POST', skipAuth: true }),
    ).rejects.toMatchObject({
      status: 401,
      code: 'INVALID_CREDENTIALS',
      message: '邮箱或密码不正确',
    });

    const onPermChanged = vi.fn();
    registerPermissionChangedHandler(onPermChanged);
    setStoredToken('tok-team-disabled');
    await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({
      status: 403,
      code: 'TEAM_DISABLED',
    });
    expect(onPermChanged).toHaveBeenCalledTimes(1);

    const onUnauth = vi.fn();
    registerUnauthorizedHandler(onUnauth);
    setStoredToken('tok-same-401');
    await expect(apiFetch('/api/v1/admin/ping')).rejects.toMatchObject({ status: 401 });
    expect(onUnauth).toHaveBeenCalledTimes(1);

    // Rapid second 401 on the SAME token is debounced while unauthorizedPending=true
    // Restore token via localStorage directly without calling setStoredToken (which clears the flag)
    localStorage.setItem('apicloud_token_v1', 'tok-same-401');
    await expect(apiFetch('/api/v1/admin/ping')).rejects.toMatchObject({ status: 401 });
    expect(onUnauth).toHaveBeenCalledTimes(1);

    // After resetApiClientStateForTest(), unauthorizedPending is cleared and next 401 fires immediately
    localStorage.setItem('apicloud_token_v1', 'tok-same-401');
    resetApiClientStateForTest();
    await expect(apiFetch('/api/v1/admin/ping')).rejects.toMatchObject({ status: 401 });
    expect(onUnauth).toHaveBeenCalledTimes(2);
    expect(router.callsFor('/api/v1/admin/ping')).toHaveLength(3);
  });
});
