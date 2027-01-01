import { describe, expect, it, vi } from 'vitest';
import { QueryClient } from '@tanstack/react-query';
import {
  ApiError,
  apiFetch,
  clearPrivateSnapshots,
  getStoredToken,
  getTokenFingerprint,
  isSessionInvalidError,
  loadMatchingAuthSnapshot,
  loadSnapshotWithMeta,
  registerPermissionChangedHandler,
  registerUnauthorizedHandler,
  removeSnapshot,
  saveMatchingAuthSnapshot,
  saveSnapshot,
  setStoredToken,
  shouldRetryQuery,
} from '../api/client';
import { CODEX_MODEL_PRESETS, escapeTomlBasicString } from '../components/CodexConfigModal';
import { hasOpenModals, modalStack } from '../components/ModalDialog';
import { deriveErrorViewState, successRateColorClass } from '../components/PulseMatrix';
import { loadStoredLocale, persistLocale, translate } from '../i18n';
import { parseOAuthCallback } from '../pages/AdminAccountsPage';
import {
  accountSortTier,
  formatCompactNumber,
  formatDurationMs,
  formatMultiplier,
  formatRelativeTime,
  isLikelyPrivateOrReservedHost,
  parseQuickProxyLines,
  pulseColorVar,
  quotaRatio,
  quotaRawRatio,
  sortAccountsByHealth,
  sortApiKeysByUsage,
} from '../utils/format';
import { prefetchRouteData } from '../utils/prefetch';
import type { AccountItem, ApiKeyItem, UserProfile } from '../types';

function createMemoryStorage() {
  const store = new Map<string, string>();
  return {
    store,
    storage: {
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
    },
  };
}

describe('APICloud Frontend Core Logic (R2 Hardened)', () => {
  it('sorts OpenAI accounts using 3-tier health priority and tolerates null/undefined status', () => {
    expect(accountSortTier(null)).toBe(2);
    expect(accountSortTier(undefined)).toBe(2);
    expect(accountSortTier('active')).toBe(0);
    expect(accountSortTier('quota_paused')).toBe(0);
    expect(accountSortTier('rate_limited')).toBe(1);
    expect(accountSortTier('disabled')).toBe(2);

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

  it('formats numbers, durations, multipliers, and quota ratios including overdraw & negatives', () => {
    expect(formatCompactNumber(1500)).toBe('1.5K');
    expect(formatCompactNumber(-2500)).toBe('-2.5K');
    expect(formatCompactNumber(Number.NaN)).toBe('—');
    expect(formatDurationMs(null)).toBe('—');
    expect(formatDurationMs(350)).toBe('350ms');
    expect(formatDurationMs(2450)).toBe('2.45s');
    expect(formatMultiplier('1.50')).toBe('1.5x');
    expect(formatMultiplier('bad')).toBe('1x');
    expect(quotaRawRatio(150, 100)).toBe(1.5);
    expect(quotaRatio(150, 100)).toBe(1);
    expect(quotaRawRatio(5, 0)).toBe(1);
    expect(quotaRawRatio(5, null)).toBe(0);
  });

  it('derives monitor error degradation and maps real active/empty pulse slots', () => {
    expect(deriveErrorViewState(true, null)).toBe('ok');
    expect(deriveErrorViewState(true, new Error('timeout'))).toBe('stale');
    expect(deriveErrorViewState(false, new Error('offline'))).toBe('empty_error');

    expect(pulseColorVar(null, 'empty')).toBe('var(--hc-empty)');
    expect(pulseColorVar(100, 'active')).toBe('var(--hc-10)');
    expect(pulseColorVar(0, 'active')).toBe('var(--hc-0)');

    expect(successRateColorClass(0, true)).toContain('--sem-red');
    expect(successRateColorClass(0.96, true)).toContain('--sem-amber');
    expect(successRateColorClass(0.995, true)).toContain('--sem-green');
    expect(successRateColorClass(0, false)).toContain('--text-tertiary');
  });

  it('parses public quick proxy lines, flags private/SSRF hosts, enforces 100-char names, and rejects bare IPv6', () => {
    const res = parseQuickProxyLines(`
      # comment line should be ignored
      socks5://u1:p1@jp-edge.example.com:1080
      http://us-static.example.net:8080
      https://alice:s%40cret@proxy.example.org:443 #us-res-1
      1.1.1.1:3128:bob:pw123
      http://alice:p#ss/w@rd@edge2.example.com:8080 #alias-one
      https://[2606:4700:4700::1111]:443 #ipv6-node
      http://1.2.3.4:8080/foo@bar
      socks5://bob:bad%ZZpass@1.2.3.4:1080
      http://1.2.3.4:80abc
      2001:4860:4860::8888:8080
      http://proxy.example.com:8080 #${'a'.repeat(105)}
    `);

    expect(res.valid).toEqual([
      {
        name: 'socks5-jp-edge.example.com:1080',
        protocol: 'socks5',
        host: 'jp-edge.example.com',
        port: 1080,
        username: 'u1',
        password: 'p1',
      },
      {
        name: 'http-us-static.example.net:8080',
        protocol: 'http',
        host: 'us-static.example.net',
        port: 8080,
        username: null,
        password: null,
      },
      {
        name: 'us-res-1',
        protocol: 'https',
        host: 'proxy.example.org',
        port: 443,
        username: 'alice',
        password: 's@cret',
      },
      {
        name: 'http-1.1.1.1:3128',
        protocol: 'http',
        host: '1.1.1.1',
        port: 3128,
        username: 'bob',
        password: 'pw123',
      },
      {
        name: 'alias-one',
        protocol: 'http',
        host: 'edge2.example.com',
        port: 8080,
        username: 'alice',
        password: 'p#ss/w@rd',
      },
      {
        name: 'ipv6-node',
        protocol: 'https',
        host: '2606:4700:4700::1111',
        port: 443,
        username: null,
        password: null,
      },
      {
        name: 'http-1.2.3.4:8080',
        protocol: 'http',
        host: '1.2.3.4',
        port: 8080,
        username: null,
        password: null,
      },
    ]);
    expect(res.errors).toHaveLength(4);
    expect(isLikelyPrivateOrReservedHost('192.168.1.1')).toBe(true);
    expect(isLikelyPrivateOrReservedHost('10.0.0.5')).toBe(true);
    expect(isLikelyPrivateOrReservedHost('127.0.0.1')).toBe(true);
    expect(isLikelyPrivateOrReservedHost('localhost')).toBe(true);
    expect(isLikelyPrivateOrReservedHost('proxy.example.com')).toBe(false);
    expect(isLikelyPrivateOrReservedHost('1.1.1.1')).toBe(false);
    expect(isLikelyPrivateOrReservedHost('203.0.113.25')).toBe(true);

    const privRes = parseQuickProxyLines('http://192.168.1.1:8080');
    expect(privRes.warnings).toHaveLength(1);
  });

  it('excludes all 4xx errors (including 400, 408, 422, 429) from React Query retry', () => {
    for (const status of [400, 401, 403, 404, 408, 409, 422, 429]) {
      expect(shouldRetryQuery(0, new ApiError(status, 'ERR', 'client error'))).toBe(false);
    }
    expect(shouldRetryQuery(0, new ApiError(502, 'BAD_GATEWAY', 'upstream'))).toBe(true);
    expect(shouldRetryQuery(1, new ApiError(502, 'BAD_GATEWAY', 'upstream'))).toBe(false);
    expect(shouldRetryQuery(0, new Error('network'))).toBe(true);
  });

  it('strictly parses OAuth callback URLs, rejects error callbacks & state mismatches (R2-161)', () => {
    expect(
      parseOAuthCallback('HTTP://localhost:1455/auth/callback?code=abc123&state=st1', 'st1'),
    ).toEqual({ code: 'abc123', error: null, stateMismatch: false });

    expect(
      parseOAuthCallback('localhost:1455/auth/callback?code=xyz999&state=st1', 'st1'),
    ).toEqual({ code: 'xyz999', error: null, stateMismatch: false });

    const denied = parseOAuthCallback(
      'http://localhost:1455/auth/callback?error=access_denied&error_description=User+cancelled',
      'st1',
    );
    expect(denied.code).toBe('');
    expect(denied.error).toContain('access_denied');

    const mismatch = parseOAuthCallback(
      'http://localhost:1455/auth/callback?code=abc123&state=wrong_state',
      'st1',
    );
    expect(mismatch.code).toBe('');
    expect(mismatch.stateMismatch).toBe(true);
  });

  it('escapes TOML control characters including tabs and aligns Codex model presets (R2-113)', () => {
    expect(escapeTomlBasicString('sk-a"b\\c\t\x07\n\r')).toBe('sk-a\\"b\\\\c\\t\\u0007');
    expect(CODEX_MODEL_PRESETS).toEqual([
      'gpt-6.3-astra',
      'gpt-6.2-astra',
      'gpt-6.2-sol',
      'gpt-6.1-sol',
      'gpt-6.1-terra',
    ]);
  });

  it('tracks modalStack and hasOpenModals cleanly', () => {
    expect(hasOpenModals()).toBe(false);
    const sym = Symbol('test-modal');
    modalStack.push(sym);
    expect(hasOpenModals()).toBe(true);
    modalStack.pop();
    expect(hasOpenModals()).toBe(false);
  });

  it('heals corrupted snapshots, enforces Retry-After / HTML stripping / JSON validation, and notifies permission 403s', async () => {
    const { store, storage } = createMemoryStorage();
    vi.stubGlobal('localStorage', storage);
    const on401 = vi.fn();
    const onPerm403 = vi.fn();
    registerUnauthorizedHandler(on401);
    registerPermissionChangedHandler(onPerm403);

    try {
      // Corrupted auth snapshot must self-heal instead of throwing TypeError (R2-076)
      const tok = 'eyJhbGciOiJIUzI1NiJ9.payload.sig1234567890';
      setStoredToken(tok);
      expect(getTokenFingerprint(tok)).toBe(`${tok.length}:${tok.slice(-16)}`);
      store.set('apicloud_snap_v1:auth-me', JSON.stringify({ ts: Date.now(), data: null }));
      expect(loadMatchingAuthSnapshot()).toBeUndefined();
      expect(store.has('apicloud_snap_v1:auth-me')).toBe(false);

      // Valid auth snapshot round-trip
      const profile: UserProfile = {
        id: 1,
        email: 'admin@example.com',
        username: 'Admin',
        role: 'admin',
        status: 'active',
        concurrency_limit: 5,
        quota: {
          usage_5h: '0',
          usage_1d: '0',
          usage_7d: '0',
          usage_total: '0',
          limit_5h: null,
          limit_1d: null,
          limit_7d: null,
          limit_total: null,
        },
        team: null,
      };
      saveMatchingAuthSnapshot(profile, tok);
      expect(loadMatchingAuthSnapshot()?.data.id).toBe(1);

      // removeSnapshot and clearPrivateSnapshots
      saveSnapshot('channel-monitor:3h', { range: '3h' });
      clearPrivateSnapshots();
      expect(loadMatchingAuthSnapshot()).toBeUndefined();
      expect(loadSnapshotWithMeta<{ range: string }>('channel-monitor:3h')?.data).toEqual({
        range: '3h',
      });
      removeSnapshot('channel-monitor:3h');
      expect(loadSnapshotWithMeta('channel-monitor:3h')).toBeUndefined();

      // Case-insensitive Application/JSON header parsing (R2-159)
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { 'content-type': 'Application/JSON; charset=utf-8' },
          }),
        ),
      );
      await expect(apiFetch<{ ok: boolean }>('/api/v1/health')).resolves.toEqual({ ok: true });

      // 200 HTML response from misconfigured reverse proxy must reject instead of returning null (R2-094)
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response('<html><body>Bad Proxy</body></html>', {
            status: 200,
            headers: { 'content-type': 'text/html' },
          }),
        ),
      );
      await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({
        code: 'INVALID_RESPONSE_FORMAT',
      });

      // 502 HTML error response must strip tags & truncate cleanly (R2-159)
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response('<html><head><title>502</title></head><body><h1>502 Bad Gateway</h1></body></html>', {
            status: 502,
            headers: { 'content-type': 'text/html' },
          }),
        ),
      );
      await expect(apiFetch('/api/v1/me/keys')).rejects.toSatisfy(
        (err: ApiError) => err.status === 502 && !err.message.includes('<html>'),
      );

      // 429 Retry-After header exposure (R2-159)
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ error: { code: 'RATE_LIMITED', message: 'slow down' } }), {
            status: 429,
            headers: { 'content-type': 'application/json', 'retry-after': '42' },
          }),
        ),
      );
      await expect(apiFetch('/api/v1/me/keys')).rejects.toMatchObject({
        status: 429,
        retryAfterSec: 42,
      });

      // Permission-changed 403 triggers handler without clearing token (R2-156)
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ error: { code: 'ADMIN_REQUIRED', message: 'denied' } }), {
            status: 403,
            headers: { 'content-type': 'application/json' },
          }),
        ),
      );
      await expect(apiFetch('/api/v1/admin/overview')).rejects.toMatchObject({
        status: 403,
        code: 'ADMIN_REQUIRED',
      });
      expect(onPerm403).toHaveBeenCalledTimes(1);
      expect(getStoredToken()).toBe(tok);

      // Session-invalid 401 clears token and triggers unauthorized handler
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

      // Locale persistence round-trip (R2-183)
      expect(loadStoredLocale()).toBe('zh-CN');
      persistLocale('en-US');
      expect(loadStoredLocale()).toBe('en-US');
      expect(translate('en-US', 'signIn')).toBe('Sign in');

      // Future snapshot timestamp rejected & future relative time clamps to 刚刚
      store.set(
        'apicloud_snap_v1:clock-skew',
        JSON.stringify({ ts: Date.now() + 300_000, data: { ok: true } }),
      );
      expect(loadSnapshotWithMeta('clock-skew', 120_000)).toBeUndefined();
      expect(formatRelativeTime(new Date(Date.now() + 60_000).toISOString())).toBe('1 分钟后');

      expect(isSessionInvalidError(new ApiError(401, 'INVALID_TOKEN', 'expired'))).toBe(true);
      expect(isSessionInvalidError(new ApiError(403, 'USER_DISABLED', 'disabled'))).toBe(true);
      expect(isSessionInvalidError(new ApiError(400, 'USER_DISABLED', 'target disabled'))).toBe(false);
    } finally {
      registerUnauthorizedHandler(null);
      registerPermissionChangedHandler(null);
      vi.unstubAllGlobals();
    }
  });

  it('skips member prefetch when user still needs team onboarding (R2-089, R2-171)', () => {
    const qc = new QueryClient();
    const prefetchSpy = vi.spyOn(qc, 'prefetchQuery');
    const pendingUser: UserProfile = {
      id: 2,
      email: 'new@example.com',
      username: 'New',
      role: 'member',
      status: 'active',
      concurrency_limit: 5,
      quota: {
        usage_5h: '0',
        usage_1d: '0',
        usage_7d: '0',
        usage_total: '0',
        limit_5h: null,
        limit_1d: null,
        limit_7d: null,
        limit_total: null,
      },
      team: {
        team_id: 1,
        team_name: 'SRE',
        team_slug: 'sre',
        team_role: 'member',
        join_status: 'pending',
        default_group_id: 1,
      },
    };
    prefetchRouteData(qc, 'me-keys', pendingUser);
    expect(prefetchSpy).not.toHaveBeenCalled();
  });
});
