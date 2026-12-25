import { describe, expect, it, vi } from 'vitest';
import appSource from '../App.tsx?raw';
import teamPortalSource from '../pages/TeamPortalPage.tsx?raw';
import {
  ApiError,
  apiFetch,
  clearPrivateSnapshots,
  getStoredToken,
  getTokenFingerprint,
  isSessionInvalidError,
  loadSnapshotWithMeta,
  registerUnauthorizedHandler,
  saveSnapshot,
  setStoredToken,
  shouldRetryQuery,
} from '../api/client';
import { escapeTomlBasicString } from '../components/CodexConfigModal';
import { deriveErrorViewState, successRateColorClass } from '../components/PulseMatrix';
import {
  formatRelativeTime,
  parseQuickProxyLines,
  pulseColorVar,
  sortAccountsByHealth,
  sortApiKeysByUsage,
} from '../utils/format';
import type { AccountItem, ApiKeyItem } from '../types';

describe('APICloud Frontend Core Logic', () => {
  it('sorts OpenAI accounts using 3-tier health priority (tier -> 7d usage DESC -> name ASC)', () => {
    const accounts: AccountItem[] = [
      {
        id: 1,
        name: 'disabled-a',
        auth_type: 'oauth',
        status: 'disabled',
        schedulable: false,
        runtime_status: 'disabled',
        sort_tier: 2,
        priority: 1,
        concurrency_active: 0,
        concurrency: 5,
        rate_multiplier: '1',
        proxy_id: null,
        group_ids: [1],
        expires_at: null,
        error_message: null,
        usage_7d_percent: 99,
      },
      {
        id: 2,
        name: 'err-b',
        auth_type: 'oauth',
        status: 'error',
        schedulable: true,
        runtime_status: 'error',
        sort_tier: 1,
        priority: 1,
        concurrency_active: 0,
        concurrency: 5,
        rate_multiplier: '1',
        proxy_id: null,
        group_ids: [1],
        expires_at: null,
        error_message: '401',
        usage_7d_percent: 50,
      },
      {
        id: 3,
        name: 'active-low',
        auth_type: 'oauth',
        status: 'active',
        schedulable: true,
        runtime_status: 'active',
        sort_tier: 0,
        priority: 2,
        concurrency_active: 1,
        concurrency: 6,
        rate_multiplier: '1',
        proxy_id: null,
        group_ids: [1],
        expires_at: null,
        error_message: null,
        usage_7d_percent: 30,
      },
      {
        id: 4,
        name: 'quota-paused-high',
        auth_type: 'oauth',
        status: 'active',
        schedulable: true,
        runtime_status: 'quota_paused',
        sort_tier: 0,
        priority: 2,
        concurrency_active: 0,
        concurrency: 6,
        rate_multiplier: '1',
        proxy_id: null,
        group_ids: [1],
        expires_at: null,
        error_message: null,
        usage_7d_percent: 95,
      },
    ];

    const sorted = sortAccountsByHealth(accounts);
    expect(sorted.map((a) => a.name)).toEqual([
      'quota-paused-high',
      'active-low',
      'err-b',
      'disabled-a',
    ]);
  });

  it('sorts API keys by 1d > 7d consumption descending', () => {
    const mk = (id: number, u1: string, u7: string): ApiKeyItem => ({
      id,
      name: `k-${id}`,
      masked_key: `sk-123456…000${id}`,
      status: 'active',
      group_id: 1,
      group_name: 'Default',
      quota_limit: null,
      quota_used: u7,
      rate_limit_5h: null,
      rate_limit_1d: null,
      rate_limit_7d: null,
      usage_5h: '0',
      usage_1d: u1,
      usage_7d: u7,
      last_used_at: null,
      created_at: new Date().toISOString(),
    });

    const sorted = sortApiKeysByUsage([
      mk(1, '10', '100'),
      mk(2, '5', '500'),
      mk(3, '20', '20'),
      mk(4, '10', '200'),
    ]);
    expect(sorted.map((k) => k.id)).toEqual([3, 4, 1, 2]);
  });

  it('derives 3-state monitor error degradation and distinguishes gap vs empty slots', () => {
    expect(deriveErrorViewState(true, null)).toBe('ok');
    expect(deriveErrorViewState(true, new Error('timeout'))).toBe('stale');
    expect(deriveErrorViewState(false, new Error('offline'))).toBe('empty_error');

    expect(pulseColorVar(null, 'gap')).toBe('var(--hc-gap)');
    expect(pulseColorVar(null, 'empty')).toBe('var(--hc-empty)');
    expect(pulseColorVar(100, 'ok')).toBe('var(--hc-10)');
    expect(pulseColorVar(0, 'ok')).toBe('var(--hc-0)');
  });

  it('enforces strictly read-only Team TL UI with zero mutation HTTP methods', () => {
    expect(teamPortalSource).not.toMatch(/method:\s*['"](POST|PUT|PATCH|DELETE)['"]/i);
    expect(teamPortalSource).toContain('仅查看（只读）');
  });

  it('parses quick batch proxy lines across http, https, socks5, socks5h, and shorthand formats', () => {
    const res = parseQuickProxyLines(`
      socks5://u1:p1@192.168.1.1:1080
      http://192.168.1.2:8080
      https://alice:s%40cret@proxy.example.com:443 #us-res-1
      10.0.0.5:3128:bob:pw123
      bad-line-no-port
    `);
    expect(res.errors).toHaveLength(1);
    expect(res.valid).toEqual([
      { name: 'socks5-192.168.1.1:1080', protocol: 'socks5', host: '192.168.1.1', port: 1080, username: 'u1', password: 'p1' },
      { name: 'http-192.168.1.2:8080', protocol: 'http', host: '192.168.1.2', port: 8080, username: null, password: null },
      { name: 'us-res-1', protocol: 'https', host: 'proxy.example.com', port: 443, username: 'alice', password: 's@cret' },
      { name: 'http-10.0.0.5:3128', protocol: 'http', host: '10.0.0.5', port: 3128, username: 'bob', password: 'pw123' },
    ]);
  });

  it('skips React Query retries for 401/403/404 and retries once for transient errors', () => {
    expect(shouldRetryQuery(0, new ApiError(401, 'INVALID_TOKEN', 'expired'))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError(403, 'FORBIDDEN', 'denied'))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError(404, 'NOT_FOUND', 'missing'))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError(502, 'BAD_GATEWAY', 'upstream'))).toBe(true);
    expect(shouldRetryQuery(1, new ApiError(502, 'BAD_GATEWAY', 'upstream'))).toBe(false);
    expect(shouldRetryQuery(0, new Error('network'))).toBe(true);
  });

  it('tracks snapshot timestamps, clears only private snapshots, and triggers 401 handler', async () => {
    const store = new Map<string, string>();
    const mockStorage = {
      get length() {
        return store.size;
      },
      key: (i: number) => Array.from(store.keys())[i] ?? null,
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v);
      },
      removeItem: (k: string) => {
        store.delete(k);
      },
      clear: () => {
        store.clear();
      },
    };
    vi.stubGlobal('localStorage', mockStorage);

    try {
      const sampleTok = 'eyJhbGciOiJIUzI1NiJ9.payload.sig1234567890';
      setStoredToken(sampleTok);
      expect(getTokenFingerprint()).toBe(`${sampleTok.length}:${sampleTok.slice(-16)}`);
      saveSnapshot('channel-monitor:3h', { range: '3h' });
      saveSnapshot('auth-me', { profile: { id: 1 } });

      const meta = loadSnapshotWithMeta<{ range: string }>('channel-monitor:3h', 60_000);
      expect(meta?.data).toEqual({ range: '3h' });
      expect(typeof meta?.ts).toBe('number');

      clearPrivateSnapshots();
      expect(loadSnapshotWithMeta('channel-monitor:3h', 60_000)?.data).toEqual({ range: '3h' });
      expect(loadSnapshotWithMeta('auth-me', 60_000)).toBeUndefined();

      const on401 = vi.fn();
      registerUnauthorizedHandler(on401);

      // Non-session 401 (e.g. WRONG_PASSWORD during password change) must NOT kick user out
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ error: { code: 'WRONG_PASSWORD', message: 'wrong pw' } }), {
            status: 401,
            headers: { 'content-type': 'application/json' },
          }),
        ),
      );
      await expect(apiFetch('/api/v1/auth/password', { method: 'PUT' })).rejects.toMatchObject({
        status: 401,
        code: 'WRONG_PASSWORD',
      });
      expect(getStoredToken()).toBe(sampleTok);
      expect(on401).not.toHaveBeenCalled();

      // Session-invalid 401 (INVALID_TOKEN) must clear token and trigger handler
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ error: { code: 'INVALID_TOKEN', message: 'expired' } }), {
            status: 401,
            headers: { 'content-type': 'application/json' },
          }),
        ),
      );

      await expect(apiFetch('/api/v1/me/dashboard')).rejects.toMatchObject({ status: 401 });
      expect(getStoredToken()).toBeNull();
      expect(on401).toHaveBeenCalledTimes(1);

      // Clearing token + private snapshots prevents auth-me snapshot resurrection on logout
      saveSnapshot('auth-me', { tokenFp: `${sampleTok.length}:${sampleTok.slice(-16)}`, profile: { id: 1 } });
      setStoredToken(null);
      clearPrivateSnapshots();
      expect(getTokenFingerprint()).toBeNull();
      expect(loadSnapshotWithMeta('auth-me', 60_000)).toBeUndefined();
    } finally {
      registerUnauthorizedHandler(null);
      vi.unstubAllGlobals();
    }
  });

  it('guards quick proxy parser against malformed % encodings, passwords with # or /, and IPv6 literals (F-022, F-049)', () => {
    const res = parseQuickProxyLines(`
      # comment line should be ignored
      http://alice:p#ss/w@rd@proxy.example.com:8080 #alias-one
      socks5://bob:bad%ZZpass@1.2.3.4:1080
      https://[2001:db8::1]:443 #ipv6-node
      http://1.2.3.4:80abc
    `);
    expect(res.valid).toEqual([
      {
        name: 'alias-one',
        protocol: 'http',
        host: 'proxy.example.com',
        port: 8080,
        username: 'alice',
        password: 'p#ss/w@rd',
      },
      {
        name: 'ipv6-node',
        protocol: 'https',
        host: '2001:db8::1',
        port: 443,
        username: null,
        password: null,
      },
    ]);
    expect(res.errors).toHaveLength(2);
    expect(res.errors[0].reason).toContain('百分号编码');
    expect(res.errors[1].reason).toContain('端口无效');
  });

  it('ignores stale 401 from an old session token after account switch (F-050)', async () => {
    const store = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      get length() {
        return store.size;
      },
      key: (i: number) => Array.from(store.keys())[i] ?? null,
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v);
      },
      removeItem: (k: string) => {
        store.delete(k);
      },
      clear: () => {
        store.clear();
      },
    });
    const on401 = vi.fn();
    registerUnauthorizedHandler(on401);
    try {
      setStoredToken('TOKEN_OLD_SESSION');
      let resolveFetch!: (res: Response) => void;
      vi.stubGlobal(
        'fetch',
        vi.fn().mockImplementation(
          () =>
            new Promise<Response>((resolve) => {
              resolveFetch = resolve;
            }),
        ),
      );
      const pending = apiFetch('/api/v1/me/keys');
      // User switches account before old request returns 401
      setStoredToken('TOKEN_NEW_SESSION');
      resolveFetch(
        new Response(JSON.stringify({ error: { code: 'INVALID_TOKEN', message: 'expired' } }), {
          status: 401,
          headers: { 'content-type': 'application/json' },
        }),
      );
      await expect(pending).rejects.toMatchObject({ status: 401, code: 'INVALID_TOKEN' });
      expect(getStoredToken()).toBe('TOKEN_NEW_SESSION');
      expect(on401).not.toHaveBeenCalled();
    } finally {
      registerUnauthorizedHandler(null);
      vi.unstubAllGlobals();
    }
  });

  it('rejects future snapshot timestamps, classifies session 401s, colors low success rate red, and escapes TOML (F-020, F-076, F-077, F-088)', () => {
    const store = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      get length() {
        return store.size;
      },
      key: (i: number) => Array.from(store.keys())[i] ?? null,
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v);
      },
      removeItem: (k: string) => {
        store.delete(k);
      },
      clear: () => {
        store.clear();
      },
    });
    try {
      store.set(
        'apicloud_snap_v1:clock-skew',
        JSON.stringify({ ts: Date.now() + 300_000, data: { ok: true } }),
      );
      expect(loadSnapshotWithMeta('clock-skew', 120_000)).toBeUndefined();
      expect(formatRelativeTime(new Date(Date.now() + 60_000).toISOString())).toBe('刚刚');

      expect(isSessionInvalidError(new ApiError(401, 'INVALID_TOKEN', 'expired'))).toBe(true);
      expect(isSessionInvalidError(new ApiError(403, 'USER_DISABLED', 'disabled'))).toBe(true);
      expect(isSessionInvalidError(new ApiError(400, 'USER_DISABLED', 'target disabled'))).toBe(false);
      expect(isSessionInvalidError(new ApiError(401, 'WRONG_PASSWORD', 'wrong'))).toBe(false);
      expect(isSessionInvalidError(new ApiError(503, 'SERVICE_UNAVAILABLE', 'down'))).toBe(false);

      // CR-F-07: URL without userinfo but `@` in path must not be mis-split
      const pathAt = parseQuickProxyLines('http://1.2.3.4:8080/foo@bar');
      expect(pathAt.errors).toHaveLength(0);
      expect(pathAt.valid).toEqual([
        {
          name: 'http-1.2.3.4:8080',
          protocol: 'http',
          host: '1.2.3.4',
          port: 8080,
          username: null,
          password: null,
        },
      ]);

      expect(successRateColorClass(0, true)).toContain('--sem-red');
      expect(successRateColorClass(0.96, true)).toContain('--sem-amber');
      expect(successRateColorClass(0.995, true)).toContain('--sem-green');
      expect(successRateColorClass(0, false)).toContain('--text-tertiary');

      expect(escapeTomlBasicString('sk-a"b\\c\n\r')).toBe('sk-a\\"b\\\\c');
      expect(appSource).toContain('PageErrorBoundary');
      expect(appSource).toContain('clearPrivateSnapshots()');
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
