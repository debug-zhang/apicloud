import { createElement } from 'react';
import { QueryClient } from '@tanstack/react-query';
import { render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { setStoredToken } from '../../api/client';
import {
  I18nContext,
  loadStoredLocale,
  persistLocale,
  translate,
  useI18n,
  type I18nKey,
} from '../../i18n';
import {
  createAccountItem,
  createAdminUser,
  createApiKeyItem,
  createChannelMonitorResponse,
  createMemberUser,
  createOnboardingMemberUser,
  createTeamMembership,
  createTlUser,
  installFetchMock,
} from '../../test/testUtils';
import {
  accountSortTier,
  addDaysToDatetimeLocal,
  copyToClipboard,
  datetimeLocalInputToIso,
  formatCompactNumber,
  formatCreditsBalance,
  formatDurationMs,
  formatExactTime,
  formatMultiplier,
  formatPct,
  formatProxyExpiry,
  formatQuotaUsd,
  formatRelativeTime,
  formatResetCountdown,
  formatSubscriptionExpiry,
  formatUsd,
  isLikelyPrivateOrReservedHost,
  isoToDatetimeLocalInput,
  parseLimit,
  parseQuickProxyLines,
  pulseColorVar,
  quotaRatio,
  quotaRawRatio,
  sortAccountsByHealth,
  sortApiKeysByUsage,
  toNum,
} from '../../utils/format';
import {
  abortAllPrefetches,
  pageLoaders,
  prefetchRouteData,
  preloadRouteChunk,
} from '../../utils/prefetch';

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('utils/format: numeric, currency, duration & time formatters', () => {
  it('handles toNum across null/empty/valid/invalid/non-finite inputs', () => {
    expect(toNum(null)).toBe(0);
    expect(toNum(undefined, 9)).toBe(9);
    expect(toNum('', 5)).toBe(5);
    expect(toNum('42.5')).toBe(42.5);
    expect(toNum(-12.25)).toBe(-12.25);
    expect(toNum('not-a-num', -1)).toBe(-1);
    expect(toNum(Number.NaN, 7)).toBe(7);
    expect(toNum(Number.POSITIVE_INFINITY, 3)).toBe(3);
    expect(toNum(Number.NEGATIVE_INFINITY, 4)).toBe(4);
  });

  it('formats USD values with null->∞, invalid->—, tiny positive <$0.01, zero, negatives & custom digits', () => {
    expect(formatUsd(null)).toBe('∞');
    expect(formatUsd(undefined)).toBe('∞');
    expect(formatUsd('')).toBe('∞');
    expect(formatUsd('bad')).toBe('—');
    expect(formatUsd(Number.NaN)).toBe('—');
    expect(formatUsd(Number.POSITIVE_INFINITY)).toBe('—');
    expect(formatUsd(0)).toBe('$0.00');
    expect(formatUsd(-3.5)).toBe('$-3.50');
    expect(formatUsd(0.004)).toBe('<$0.01');
    expect(formatUsd(0.004, 4)).toBe('$0.0040');
    expect(formatUsd(0.01)).toBe('$0.01');
    expect(formatUsd('123.456')).toBe('$123.46');
  });

  it('formats quota USD stripping trailing zeros and handling edge values', () => {
    expect(formatQuotaUsd(null)).toBe('∞');
    expect(formatQuotaUsd(undefined)).toBe('∞');
    expect(formatQuotaUsd('')).toBe('∞');
    expect(formatQuotaUsd('nan')).toBe('—');
    expect(formatQuotaUsd(Number.POSITIVE_INFINITY)).toBe('—');
    expect(formatQuotaUsd('100.00000000')).toBe('$100');
    expect(formatQuotaUsd(0)).toBe('$0');
    expect(formatQuotaUsd('0.50000000')).toBe('$0.5');
    expect(formatQuotaUsd('12.345678')).toBe('$12.3457');
    expect(formatQuotaUsd(-5.00000001)).toBe('$-5');
  });

  it('formats multipliers, compact numbers, percentages & durations across boundaries', () => {
    expect(formatMultiplier('1.5000')).toBe('1.5x');
    expect(formatMultiplier(0.0001)).toBe('0.0001x');
    expect(formatMultiplier(null)).toBe('1x');
    expect(formatMultiplier('invalid', '—')).toBe('—');
    expect(formatMultiplier(Number.POSITIVE_INFINITY)).toBe('1x');

    expect(formatCompactNumber(null)).toBe('—');
    expect(formatCompactNumber(undefined)).toBe('—');
    expect(formatCompactNumber(Number.NaN)).toBe('—');
    expect(formatCompactNumber(Number.POSITIVE_INFINITY)).toBe('—');
    expect(formatCompactNumber(0)).toBe('0');
    expect(formatCompactNumber(999)).toBe('999');
    expect(formatCompactNumber(-42.4)).toBe('-42');
    expect(formatCompactNumber(1_000)).toBe('1.0K');
    expect(formatCompactNumber(-2_550)).toBe('-2.5K');
    expect(formatCompactNumber(1_000_000)).toBe('1.00M');
    expect(formatCompactNumber(-12_345_678)).toBe('-12.35M');

    expect(formatPct(null)).toBe('—');
    expect(formatPct(undefined)).toBe('—');
    expect(formatPct(Number.NaN)).toBe('—');
    expect(formatPct(Number.POSITIVE_INFINITY)).toBe('—');
    expect(formatPct(0)).toBe('0.0%');
    expect(formatPct(0.9925, 2)).toBe('99.25%');
    expect(formatPct(1.25, 0)).toBe('125%');

    expect(formatDurationMs(null)).toBe('—');
    expect(formatDurationMs(undefined)).toBe('—');
    expect(formatDurationMs(Number.NaN)).toBe('—');
    expect(formatDurationMs(Number.POSITIVE_INFINITY)).toBe('—');
    expect(formatDurationMs(0)).toBe('0ms');
    expect(formatDurationMs(999.4)).toBe('999ms');
    expect(formatDurationMs(1000)).toBe('1.00s');
    expect(formatDurationMs(12_345)).toBe('12.35s');
  });

  it('formats exact & relative timestamps across all time buckets and invalid/empty inputs', () => {
    vi.useFakeTimers();
    const now = new Date('2026-06-01T12:00:00.000Z').getTime();
    vi.setSystemTime(now);

    expect(formatExactTime(null)).toBe('—');
    expect(formatExactTime(undefined)).toBe('—');
    expect(formatExactTime('')).toBe('—');
    expect(formatExactTime('not-a-date')).toBe('not-a-date');
    expect(formatExactTime('2026-06-01T12:00:00.000Z')).toMatch(/2026/);

    expect(formatRelativeTime(null)).toBe('—');
    expect(formatRelativeTime(undefined)).toBe('—');
    expect(formatRelativeTime('')).toBe('—');
    expect(formatRelativeTime('invalid-iso')).toBe('invalid-iso');

    // Future buckets
    expect(formatRelativeTime(new Date(now + 5_000).toISOString())).toBe('即将');
    expect(formatRelativeTime(new Date(now + 35_000).toISOString())).toBe('35 秒后');
    expect(formatRelativeTime(new Date(now + 120_000).toISOString())).toBe('2 分钟后');
    expect(formatRelativeTime(new Date(now + 2 * 3600_000).toISOString())).toBe('2 小时后');
    expect(formatRelativeTime(new Date(now + 3 * 86400_000).toISOString())).toBe('3 天后');

    // Past <10s -> 刚刚
    expect(formatRelativeTime(new Date(now - 9_000).toISOString())).toBe('刚刚');
    // 10s..59s
    expect(formatRelativeTime(new Date(now - 10_000).toISOString())).toBe('10 秒前');
    expect(formatRelativeTime(new Date(now - 59_000).toISOString())).toBe('59 秒前');
    // 1m..59m
    expect(formatRelativeTime(new Date(now - 60_000).toISOString())).toBe('1 分钟前');
    expect(formatRelativeTime(new Date(now - 3599_000).toISOString())).toBe('59 分钟前');
    // 1h..23h
    expect(formatRelativeTime(new Date(now - 3600_000).toISOString())).toBe('1 小时前');
    expect(formatRelativeTime(new Date(now - 86399_000).toISOString())).toBe('23 小时前');
    // >=1d
    expect(formatRelativeTime(new Date(now - 86400_000).toISOString())).toBe('1 天前');
    expect(formatRelativeTime(new Date(now - 5 * 86400_000).toISOString())).toBe('5 天前');

    // Reset countdown
    expect(formatResetCountdown(null)).toBe('');
    expect(formatResetCountdown('bad')).toBe('');
    expect(formatResetCountdown(new Date(now - 1000).toISOString())).toBe('现在');
    expect(formatResetCountdown(new Date(now + 20 * 60_000).toISOString())).toBe('20m');
    expect(formatResetCountdown(new Date(now + (3 * 3600 + 25 * 60) * 1000).toISOString())).toBe('3h 25m');
    expect(formatResetCountdown(new Date(now + (6 * 86400 + 2 * 3600) * 1000).toISOString())).toBe('6d 2h');

    // Subscription expiry
    expect(formatSubscriptionExpiry(null)).toBeNull();
    expect(formatSubscriptionExpiry('bad')).toBeNull();
    expect(formatSubscriptionExpiry(new Date(now - 3600_000).toISOString())).toMatchObject({
      tone: 'expired',
    });
    expect(formatSubscriptionExpiry(new Date(now + 5 * 3600_000).toISOString())).toMatchObject({
      tone: 'warn',
    });
    expect(formatSubscriptionExpiry(new Date(now + 4 * 86400_000).toISOString())).toMatchObject({
      tone: 'warn',
    });
    expect(formatSubscriptionExpiry(new Date(now + 20 * 86400_000).toISOString())).toMatchObject({
      tone: 'normal',
      label: '订阅至 06/21 · 剩 20 天',
    });
    // Cross-year expiry includes YYYY/MM/DD to prevent year ambiguity
    expect(formatSubscriptionExpiry('2027-01-15T12:00:00.000Z')).toMatchObject({
      tone: 'normal',
      label: expect.stringContaining('2027/01/15'),
    });

    // Proxy expiry badges & datetime-local conversion helpers
    expect(formatProxyExpiry(null, 7, now)).toBeNull();
    expect(formatProxyExpiry('invalid', 7, now)).toBeNull();
    // Sub-second boundary: +500ms is still upcoming (not expired), 0ms and -86399.5s do not round up to 1 day
    expect(formatProxyExpiry(new Date(now + 500).toISOString(), 7, now)).toMatchObject({
      tone: 'urgent',
      badgeText: '1 小时后到期',
      remainingMs: 500,
    });
    expect(formatProxyExpiry(new Date(now).toISOString(), 7, now)).toMatchObject({
      tone: 'expired',
      badgeText: '已过期',
      remainingMs: 0,
    });
    expect(formatProxyExpiry(new Date(now - 86_399_500).toISOString(), 7, now)).toMatchObject({
      tone: 'expired',
      badgeText: '已过期',
    });
    expect(formatProxyExpiry(new Date(now - 86_400_000).toISOString(), 7, now)).toMatchObject({
      tone: 'expired',
      badgeText: '已过期 1 天',
    });
    expect(formatProxyExpiry(new Date(now - 3600_000).toISOString(), 7, now)).toMatchObject({
      tone: 'expired',
      badgeText: '已过期',
    });
    expect(formatProxyExpiry(new Date(now - 3 * 86400_000 - 1000).toISOString(), 7, now)).toMatchObject({
      tone: 'expired',
      badgeText: '已过期 3 天',
    });
    expect(formatProxyExpiry(new Date(now + 5 * 3600_000).toISOString(), 7, now)).toMatchObject({
      tone: 'urgent',
      badgeText: '5 小时后到期',
    });
    expect(formatProxyExpiry(new Date(now + 3 * 86400_000).toISOString(), 7, now)).toMatchObject({
      tone: 'urgent',
      badgeText: '3 天后到期',
    });
    expect(formatProxyExpiry(new Date(now + 7 * 86400_000).toISOString(), 7, now)).toMatchObject({
      tone: 'warn',
      badgeText: '7 天后到期',
    });
    // Invalid warnDays (< 1 or NaN) falls back to 7 days
    expect(formatProxyExpiry(new Date(now + 7 * 86400_000).toISOString(), 0, now)).toMatchObject({
      tone: 'warn',
      badgeText: '7 天后到期',
    });
    expect(formatProxyExpiry(new Date(now + 7 * 86400_000).toISOString(), Number.NaN, now)).toMatchObject({
      tone: 'warn',
      badgeText: '7 天后到期',
    });
    expect(formatProxyExpiry(new Date(now + 12 * 86400_000).toISOString(), 7, now)).toMatchObject({
      tone: 'normal',
      badgeText: '剩余 12 天',
    });
    expect(isoToDatetimeLocalInput(null)).toBe('');
    expect(isoToDatetimeLocalInput('bad')).toBe('');
    expect(isoToDatetimeLocalInput('0099-05-06T08:09:00.000Z')).toMatch(/^0099-\d{2}-\d{2}T\d{2}:\d{2}$/);
    const localVal = isoToDatetimeLocalInput('2027-01-12T00:00:00.000Z');
    expect(localVal).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/);
    expect(datetimeLocalInputToIso('')).toBeNull();
    expect(datetimeLocalInputToIso('not-a-date')).toBeUndefined();
    expect(datetimeLocalInputToIso(localVal)).toBe('2027-01-12T00:00:00.000Z');
    const extendedFromNow = addDaysToDatetimeLocal('', 30, now);
    expect(Date.parse(datetimeLocalInputToIso(extendedFromNow)!)).toBeGreaterThan(now + 29 * 86400_000);
    const extendedFromFuture = addDaysToDatetimeLocal(extendedFromNow, 30, now);
    expect(Date.parse(datetimeLocalInputToIso(extendedFromFuture)!)).toBeGreaterThan(
      Date.parse(datetimeLocalInputToIso(extendedFromNow)!) + 29 * 86400_000,
    );
    // Expired input renews from nowMs rather than from the stale past timestamp
    const expiredInput = isoToDatetimeLocalInput(new Date(now - 10 * 86400_000).toISOString());
    const renewedFromExpired = addDaysToDatetimeLocal(expiredInput, 30, now);
    const renewedMs = Date.parse(datetimeLocalInputToIso(renewedFromExpired)!);
    expect(renewedMs).toBeGreaterThan(now + 29 * 86400_000);
    expect(renewedMs).toBeLessThan(now + 31 * 86400_000);

    // Credits balance
    expect(formatCreditsBalance(null, true)).toBe('∞');
    expect(formatCreditsBalance(null, false)).toBe('—');
    expect(formatCreditsBalance(Number.NaN)).toBe('—');
    expect(formatCreditsBalance(0)).toBe('0');
    expect(formatCreditsBalance(12.5)).toBe('12.5');
    expect(formatCreditsBalance(25.0000001)).toBe('25');
  });

  it('computes parseLimit, quota ratios, sorting & pulseColorVar accurately', () => {
    expect(parseLimit(null)).toBeNull();
    expect(parseLimit(undefined)).toBeNull();
    expect(parseLimit('')).toBeNull();
    expect(parseLimit('bad')).toBeNull();
    expect(parseLimit(Number.POSITIVE_INFINITY)).toBeNull();
    expect(parseLimit('50.5')).toBe(50.5);
    expect(parseLimit(0)).toBe(0);

    expect(quotaRawRatio(10, null)).toBe(0);
    expect(quotaRawRatio(10, 0)).toBe(1);
    expect(quotaRawRatio(0, -5)).toBe(1);
    expect(quotaRawRatio(-10, 100)).toBe(0);
    expect(quotaRawRatio('150', 100)).toBe(1.5);
    expect(quotaRatio('150', 100)).toBe(1);
    expect(quotaRatio(25, 100)).toBe(0.25);

    expect(accountSortTier(' ACTIVE ')).toBe(0);
    expect(accountSortTier('normal')).toBe(0);
    expect(accountSortTier('quota_paused')).toBe(0);
    expect(accountSortTier('rate_limited')).toBe(1);
    expect(accountSortTier('overloaded')).toBe(1);
    expect(accountSortTier('temp_unschedulable')).toBe(1);
    expect(accountSortTier('error')).toBe(1);
    expect(accountSortTier('disabled')).toBe(2);
    expect(accountSortTier(null)).toBe(2);
    expect(accountSortTier(undefined)).toBe(2);

    // Fallback when sort_tier is absent, plus tie-breaking by usage_7d_percent & name
    const a1 = createAccountItem({
      id: 1,
      name: 'beta',
      sort_tier: undefined as unknown as number,
      runtime_status: 'active',
      usage_7d_percent: undefined,
    });
    const a2 = createAccountItem({
      id: 2,
      name: 'alpha',
      sort_tier: undefined as unknown as number,
      runtime_status: 'active',
      usage_7d_percent: undefined,
    });
    const a3 = createAccountItem({
      id: 3,
      name: 'gamma',
      sort_tier: 1,
      runtime_status: 'error',
      usage_7d_percent: 80,
    });
    const a4 = createAccountItem({
      id: 4,
      name: 'delta',
      sort_tier: 0,
      runtime_status: 'active',
      usage_7d_percent: 50,
    });
    const sortedAcc = sortAccountsByHealth([a3, a1, a2, a4]);
    expect(sortedAcc.map((a) => a.name)).toEqual(['delta', 'alpha', 'beta', 'gamma']);

    // sortApiKeysByUsage tie-breaking by id ascending
    const k1 = createApiKeyItem({ id: 9, usage_1d: '10', usage_7d: '50' });
    const k2 = createApiKeyItem({ id: 2, usage_1d: '10', usage_7d: '50' });
    const k3 = createApiKeyItem({ id: 5, usage_1d: '10', usage_7d: '80' });
    const k4 = createApiKeyItem({ id: 7, usage_1d: '25', usage_7d: '25' });
    expect(sortApiKeysByUsage([k1, k2, k3, k4]).map((k) => k.id)).toEqual([7, 5, 2, 9]);

    // pulseColorVar
    expect(pulseColorVar(100, 'gap')).toBe('var(--hc-gap)');
    expect(pulseColorVar(50, 'empty')).toBe('var(--hc-empty)');
    expect(pulseColorVar(null, 'active')).toBe('var(--hc-empty)');
    expect(pulseColorVar(Number.NaN, 'active')).toBe('var(--hc-empty)');
    expect(pulseColorVar(-20, 'active')).toBe('var(--hc-0)');
    expect(pulseColorVar(54, 'active')).toBe('var(--hc-5)');
    expect(pulseColorVar(140, 'active')).toBe('var(--hc-10)');
  });
});

describe('utils/format: copyToClipboard (modern API + execCommand fallback)', () => {
  it('succeeds via navigator.clipboard.writeText when available', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: { writeText },
    });
    await expect(copyToClipboard('hello-clip')).resolves.toBe(true);
    expect(writeText).toHaveBeenCalledWith('hello-clip');
  });

  it('falls back to document.execCommand when clipboard API rejects, and cleans up textarea', async () => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: { writeText: vi.fn().mockRejectedValue(new Error('insecure context')) },
    });
    const execSpy = vi.fn().mockReturnValue(true);
    Object.defineProperty(document, 'execCommand', {
      configurable: true,
      writable: true,
      value: execSpy,
    });

    await expect(copyToClipboard('fallback-text')).resolves.toBe(true);
    expect(execSpy).toHaveBeenCalledWith('copy');
    expect(document.querySelectorAll('textarea')).toHaveLength(0);
  });

  it('returns false when clipboard is missing and execCommand returns false or throws', async () => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: undefined,
    });
    Object.defineProperty(document, 'execCommand', {
      configurable: true,
      writable: true,
      value: vi.fn().mockReturnValue(false),
    });
    await expect(copyToClipboard('no-copy')).resolves.toBe(false);

    Object.defineProperty(document, 'execCommand', {
      configurable: true,
      writable: true,
      value: vi.fn(() => {
        throw new Error('execCommand blocked');
      }),
    });
    await expect(copyToClipboard('throws')).resolves.toBe(false);

    // SSR / no document fallback
    vi.stubGlobal('document', undefined);
    await expect(copyToClipboard('no-doc')).resolves.toBe(false);
  });
});

describe('utils/format: SSRF host detection & parseQuickProxyLines', () => {
  it('identifies private, loopback, CGNAT, documentation, multicast & IPv6 reserved hosts', () => {
    const privateHosts = [
      '',
      '   ',
      'localhost',
      'sub.localhost',
      'printer.local',
      'db.internal',
      'intranet',
      '0.0.0.0',
      '10.20.30.40',
      '127.0.0.1',
      '100.64.0.1',
      '100.127.255.254',
      '169.254.169.254',
      '172.16.0.1',
      '172.31.255.255',
      '192.168.0.1',
      '192.0.2.10',
      '198.18.0.1',
      '198.19.255.1',
      '198.51.100.5',
      '203.0.113.5',
      '224.0.0.1',
      '240.0.0.1',
      '::1',
      '[::1]',
      '::',
      'fc00::1',
      'fd12:3456::1',
      'fe80::1',
      '2001:db8::1',
      '::ffff:127.0.0.1',
      '::ffff:10.0.0.1',
      '::ffff:192.168.1.1',
    ];
    for (const h of privateHosts) {
      expect(isLikelyPrivateOrReservedHost(h), `expected ${h} private`).toBe(true);
    }

    const publicHosts = [
      '1.1.1.1',
      '8.8.8.8',
      '100.63.0.1',
      '100.128.0.1',
      '172.15.0.1',
      '172.32.0.1',
      '192.0.3.1',
      'proxy.example.com',
      '2606:4700:4700::1111',
    ];
    for (const h of publicHosts) {
      expect(isLikelyPrivateOrReservedHost(h), `expected ${h} public`).toBe(false);
    }
  });

  it('parses all valid quick proxy formats and rejects every malformed edge case', () => {
    const input = [
      '',
      '   # standalone comment',
      'SOCKS5H://alice:p%23w%2F%40d@jp.example.com:1080 #jp-node',
      'http://onlyuser@us.example.com:8080',
      'http://emptypass:@us2.example.com:8080',
      'http://:onlypass@uk.example.com:8080',
      'https://de.example.com:443/path@ignored?x=1',
      '[2606:4700:4700::1111]:8080',
      '[2606:4700:4700::2222]:9090:bob:pa:ss:word',
      '[2606:4700:4700::3333]:9090::emptyuserpass',
      '[2606:4700:4700::4444]:9090:bob:',
      '8.8.8.8:3128',
      '1.1.1.1:3128:user:pw:with:colons',
      '1.1.1.1:3128: :',
      'http://10.0.0.5:8080 #private-warn',
      // Error cases:
      '1.1.1.1:3128::pw:with:doublecolon',
      '://missing-proto.example.com:8080',
      'ftp://bad-proto.example.com:21',
      'http://bad%ZZuser@example.com:8080',
      'http://u:bad%ZZpass@example.com:8080',
      'http://[2606:4700::1]/noport',
      'http://[]:8080',
      'http://no-port.example.com/some/path',
      'http://example.com:80abc',
      'http://2001:4860:4860::8888:8080',
      '[2606:4700::1]',
      '[2606:4700::1]:8080:onlyuser',
      '1.2.3.4:8080:onlyuser',
      '2001:4860:4860::8888:8080',
      'http://example.com:0',
      'http://example.com:70000',
      'http://bad host.com:8080',
      `http://example.com:8080 #${'x'.repeat(101)}`,
    ].join('\n');

    const res = parseQuickProxyLines(input);
    expect(res.valid).toEqual([
      {
        name: 'jp-node',
        protocol: 'socks5h',
        host: 'jp.example.com',
        port: 1080,
        username: 'alice',
        password: 'p#w/@d',
      },
      {
        name: 'http-us.example.com:8080',
        protocol: 'http',
        host: 'us.example.com',
        port: 8080,
        username: 'onlyuser',
        password: null,
      },
      {
        name: 'http-us2.example.com:8080',
        protocol: 'http',
        host: 'us2.example.com',
        port: 8080,
        username: 'emptypass',
        password: null,
      },
      {
        name: 'http-uk.example.com:8080',
        protocol: 'http',
        host: 'uk.example.com',
        port: 8080,
        username: null,
        password: 'onlypass',
      },
      {
        name: 'https-de.example.com:443',
        protocol: 'https',
        host: 'de.example.com',
        port: 443,
        username: null,
        password: null,
      },
      {
        name: 'http-[2606:4700:4700::1111]:8080',
        protocol: 'http',
        host: '2606:4700:4700::1111',
        port: 8080,
        username: null,
        password: null,
      },
      {
        name: 'http-[2606:4700:4700::2222]:9090',
        protocol: 'http',
        host: '2606:4700:4700::2222',
        port: 9090,
        username: 'bob',
        password: 'pa:ss:word',
      },
      {
        name: 'http-[2606:4700:4700::3333]:9090',
        protocol: 'http',
        host: '2606:4700:4700::3333',
        port: 9090,
        username: null,
        password: 'emptyuserpass',
      },
      {
        name: 'http-[2606:4700:4700::4444]:9090',
        protocol: 'http',
        host: '2606:4700:4700::4444',
        port: 9090,
        username: 'bob',
        password: null,
      },
      {
        name: 'http-8.8.8.8:3128',
        protocol: 'http',
        host: '8.8.8.8',
        port: 3128,
        username: null,
        password: null,
      },
      {
        name: 'http-1.1.1.1:3128',
        protocol: 'http',
        host: '1.1.1.1',
        port: 3128,
        username: 'user',
        password: 'pw:with:colons',
      },
      {
        name: 'http-1.1.1.1:3128',
        protocol: 'http',
        host: '1.1.1.1',
        port: 3128,
        username: null,
        password: null,
      },
      {
        name: 'private-warn',
        protocol: 'http',
        host: '10.0.0.5',
        port: 8080,
        username: null,
        password: null,
      },
    ]);
    expect(res.warnings).toHaveLength(1);
    expect(res.warnings[0].reason).toContain('10.0.0.5');
    expect(res.errors).toHaveLength(18);
  });
});

describe('i18n/index: locale persistence, translation & context', () => {
  it('loads default zh-CN, persists en-US/zh-CN, rejects unknown locales & tolerates storage errors', () => {
    expect(loadStoredLocale()).toBe('zh-CN');
    persistLocale('en-US');
    expect(loadStoredLocale()).toBe('en-US');
    persistLocale('zh-CN');
    expect(loadStoredLocale()).toBe('zh-CN');

    localStorage.setItem('apicloud_locale_v1', 'ja-JP');
    expect(loadStoredLocale()).toBe('zh-CN');

    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('denied');
      },
      setItem: () => {
        throw new Error('denied');
      },
    });
    expect(loadStoredLocale()).toBe('zh-CN');
    expect(() => persistLocale('en-US')).not.toThrow();
  });

  it('translates all keys in zh-CN & en-US and falls back gracefully for missing keys', () => {
    expect(translate('zh-CN', 'appTitle')).toBe('APICloud');
    expect(translate('en-US', 'navStatus')).toBe('Channel Status Monitor');
    expect(translate('zh-CN', 'navStatus')).toBe('通道状态监控');
    expect(translate('en-US', 'statusRateLimited')).toBe('Rate Limited');
    expect(translate('zh-CN', 'statusRateLimited')).toBe('限流中');

    // Missing key fallback path
    expect(translate('en-US', 'nonexistentKey' as I18nKey)).toBeUndefined();
  });

  it('provides default I18nContext outside provider and dynamic values inside provider', () => {
    function Probe() {
      const { locale, setLocale, t } = useI18n();
      return createElement(
        'div',
        null,
        createElement('span', { 'data-testid': 'loc' }, locale),
        createElement('span', { 'data-testid': 'label' }, t('signIn')),
        createElement('button', { type: 'button', onClick: () => setLocale('en-US') }, 'switch'),
      );
    }

    const { unmount } = render(createElement(Probe));
    expect(screen.getByTestId('loc')).toHaveTextContent('zh-CN');
    expect(screen.getByTestId('label')).toHaveTextContent('登录');
    // Invoking default no-op setLocale should not throw
    screen.getByRole('button', { name: 'switch' }).click();
    unmount();

    const setLocaleSpy = vi.fn();
    render(
      createElement(
        I18nContext.Provider,
        {
          value: { locale: 'en-US', setLocale: setLocaleSpy, t: (k) => translate('en-US', k) },
        },
        createElement(Probe),
      ),
    );
    expect(screen.getByTestId('loc')).toHaveTextContent('en-US');
    expect(screen.getByTestId('label')).toHaveTextContent('Sign in');
    screen.getByRole('button', { name: 'switch' }).click();
    expect(setLocaleSpy).toHaveBeenCalledWith('en-US');
  });
});

function createPrefetchQc(): QueryClient {
  return new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: 60_000 } },
  });
}

describe('utils/prefetch: chunk preloading, route data prefetch & RBAC guards', () => {
  it('swallows rejected dynamic imports in preloadRouteChunk across all routes (R2-158)', async () => {
    const loaderKeys = Object.keys(pageLoaders) as Array<keyof typeof pageLoaders>;
    const spies = loaderKeys.map((k) =>
      vi
        .spyOn(pageLoaders, k)
        .mockImplementation(() => Promise.reject(new Error(`chunk failed: ${k}`)) as never),
    );

    const routes = [
      'status',
      'login',
      'register',
      'onboarding',
      'me-dashboard',
      'me-keys',
      'me-usage',
      'me-profile',
      'team-overview',
      'admin-overview',
      'admin-teams',
      'admin-users',
      'admin-keys',
      'admin-groups',
      'admin-proxies',
      'admin-accounts',
      'admin-settings',
      'admin-logs',
      'not-found',
    ];
    for (const r of routes) {
      expect(() => preloadRouteChunk(r)).not.toThrow();
    }
    await Promise.resolve();
    for (const spy of spies) {
      expect(spy).toHaveBeenCalled();
    }
  });

  it('prefetches public status without token, saves snapshot, and deduplicates within staleTime', async () => {
    const loaderKeys = Object.keys(pageLoaders) as Array<keyof typeof pageLoaders>;
    for (const k of loaderKeys) {
      vi.spyOn(pageLoaders, k).mockImplementation(() => Promise.resolve({} as never));
    }

    const monitor = createChannelMonitorResponse();
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/public/channel-monitor', handler: () => monitor },
    ]);

    const qc = createPrefetchQc();
    prefetchRouteData(qc, 'status');
    await vi.waitFor(() => {
      expect(qc.getQueryData(['channel-monitor', '3h'])).toEqual(monitor);
    });
    expect(router.callsFor('/api/v1/public/channel-monitor')).toHaveLength(1);
    expect(router.callsFor('/api/v1/public/channel-monitor')[0].headers.get('authorization')).toBeNull();
    expect(localStorage.getItem('apicloud_snap_v1:channel-monitor:3h')).toContain('gpt-5.3-codex');

    // Second call within staleTime (15s) does not re-fetch
    prefetchRouteData(qc, 'status');
    await Promise.resolve();
    expect(router.callsFor('/api/v1/public/channel-monitor')).toHaveLength(1);

    // Without token, protected routes do not fetch at all
    prefetchRouteData(qc, 'me-dashboard', createMemberUser());
    await Promise.resolve();
    expect(router.calls).toHaveLength(1);
  });

  it('enforces onboarding, TL and admin guards and prefetches every route payload cleanly', async () => {
    const loaderKeys = Object.keys(pageLoaders) as Array<keyof typeof pageLoaders>;
    for (const k of loaderKeys) {
      vi.spyOn(pageLoaders, k).mockImplementation(() => Promise.resolve({} as never));
    }

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/me/dashboard', handler: () => ({ ok: true }) },
      { method: 'GET', path: '/api/v1/me/keys', handler: () => ({}) }, // tests ?? [] fallback
      { method: 'GET', path: '/api/v1/me/groups', handler: () => ({}) }, // tests ?? [] fallback
      { method: 'GET', path: '/api/v1/me/usage', handler: () => ({ items: [] }) },
      { method: 'GET', path: '/api/v1/team/10/overview', handler: () => ({ readonly: true }) },
      { method: 'GET', path: '/api/v1/team/10/members', handler: () => ({ members: [] }) },
      { method: 'GET', path: '/api/v1/team/10/keys', handler: () => ({ keys: [] }) },
      { method: 'GET', path: '/api/v1/team/10/pools', handler: () => ({ pools: [] }) },
      { method: 'GET', path: '/api/v1/team/10/usage', handler: () => ({ items: [] }) },
      { method: 'GET', path: '/api/v1/admin/overview', handler: () => ({ ok: true }) },
      { method: 'GET', path: '/api/v1/admin/teams', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/groups', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/users', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/keys', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/accounts', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/proxies', handler: () => ({}) },
      { method: 'GET', path: '/api/v1/admin/settings', handler: () => ({ log_level: 'info' }) },
      { method: 'GET', path: '/api/v1/admin/usage', handler: () => ({ items: [] }) },
      { method: 'GET', path: '/api/v1/admin/errors', handler: () => ({ items: [], total: 0 }) },
    ]);

    setStoredToken('tok-prefetch-123456');

    // Onboarding member: skipped for me-keys / me-usage, allowed for me-dashboard
    const onboardingUser = createOnboardingMemberUser();
    const qc1 = createPrefetchQc();
    prefetchRouteData(qc1, 'me-keys', onboardingUser);
    prefetchRouteData(qc1, 'me-usage', onboardingUser);
    await Promise.resolve();
    expect(router.calls).toHaveLength(0);

    // Active member: member routes work, team-* and admin-* blocked
    const member = createMemberUser();
    prefetchRouteData(qc1, 'me-dashboard', member);
    prefetchRouteData(qc1, 'me-keys', member);
    prefetchRouteData(createPrefetchQc(), 'me-usage', member);
    prefetchRouteData(qc1, 'team-overview', member);
    prefetchRouteData(qc1, 'admin-overview', member);
    await vi.waitFor(() => {
      expect(qc1.getQueryData(['member-dashboard'])).toEqual({ ok: true });
      expect(qc1.getQueryData(['member-keys'])).toEqual([]);
      expect(qc1.getQueryData(['member-groups'])).toEqual([]);
      expect(router.callsFor('/api/v1/me/usage')).toHaveLength(1);
    });
    expect(router.callsFor('/api/v1/team/10/overview')).toHaveLength(0);
    expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(0);

    // Active TL: all 3 streamlined team routes + unknown team-* fallback
    const tl = createTlUser();
    for (const r of [
      'team-overview',
      'team-members',
      'team-logs',
      'team-unknown',
    ]) {
      const qct = createPrefetchQc();
      prefetchRouteData(qct, r, tl);
    }
    await vi.waitFor(() => {
      expect(router.callsFor('/api/v1/team/10/overview')).toHaveLength(1);
      expect(router.callsFor('/api/v1/team/10/members').length).toBeGreaterThanOrEqual(3);
      expect(router.callsFor('/api/v1/team/10/usage')).toHaveLength(1);
      expect(router.callsFor('/api/v1/team/10/errors')).toHaveLength(1);
    });
    expect(router.callsFor('/api/v1/team/10/keys')).toHaveLength(0);
    expect(router.callsFor('/api/v1/team/10/pools')).toHaveLength(0);

    // Pending TL: blocked from team routes
    const pendingTl = createTlUser({
      team: createTeamMembership({ team_role: 'tl', join_status: 'pending' }),
    });
    router.clearCalls();
    prefetchRouteData(createPrefetchQc(), 'team-overview', pendingTl);
    await Promise.resolve();
    expect(router.calls).toHaveLength(0);

    // Admin: all 9 admin routes prefetch
    const admin = createAdminUser();
    const adminRoutes = [
      'admin-overview',
      'admin-teams',
      'admin-users',
      'admin-keys',
      'admin-groups',
      'admin-proxies',
      'admin-accounts',
      'admin-settings',
      'admin-logs',
    ];
    let adminAccountsQc: QueryClient | null = null;
    for (const r of adminRoutes) {
      const qc = createPrefetchQc();
      if (r === 'admin-accounts') adminAccountsQc = qc;
      prefetchRouteData(qc, r, admin);
    }
    await vi.waitFor(() => {
      expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(1);
      expect(router.callsFor('/api/v1/admin/teams')).toHaveLength(2);
      expect(router.callsFor('/api/v1/admin/users')).toHaveLength(2);
      expect(router.callsFor('/api/v1/admin/keys')).toHaveLength(2);
      expect(router.callsFor('/api/v1/admin/groups').length).toBeGreaterThanOrEqual(4);
      expect(router.callsFor('/api/v1/admin/accounts')).toHaveLength(3);
      expect(router.callsFor('/api/v1/admin/proxies')).toHaveLength(2);
      expect(router.callsFor('/api/v1/admin/settings')).toHaveLength(1);
      expect(router.callsFor('/api/v1/admin/usage')).toHaveLength(1);
      expect(router.callsFor('/api/v1/admin/errors')).toHaveLength(1);
      expect(
        adminAccountsQc?.getQueryData(['admin-account-errors', 1, '7d', '', '', '', '', '']),
      ).toEqual({
        items: [],
        total: 0,
      });
    });
    const adminErrCall = router.lastCall('/api/v1/admin/errors');
    expect(adminErrCall?.searchParams.get('range')).toBe('7d');
    expect(adminErrCall?.searchParams.get('has_account')).toBe('true');
  });

  it('aligns status & me-usage prefetches with URL query params and aborts/discards on session switch (FE-02, FE-05)', async () => {
    const loaderKeys = Object.keys(pageLoaders) as Array<keyof typeof pageLoaders>;
    for (const k of loaderKeys) {
      vi.spyOn(pageLoaders, k).mockImplementation(() => Promise.resolve({} as never));
    }

    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/public/channel-monitor',
        handler: (ctx) => createChannelMonitorResponse({ range: ctx.searchParams.get('range') ?? '3h' }),
      },
      { method: 'GET', path: '/api/v1/me/keys', handler: { keys: [] } },
      { method: 'GET', path: '/api/v1/me/usage', handler: { items: [], total: 0 } },
      { method: 'GET', path: '/api/v1/me/errors', handler: { items: [], total: 0 } },
    ]);

    // 1. status route with ?range=24h -> prefetches 24h instead of hardcoded 3h
    window.history.replaceState(null, '', '/?range=24h');
    const qcStatus = createPrefetchQc();
    prefetchRouteData(qcStatus, 'status');
    await vi.waitFor(() => {
      expect(qcStatus.getQueryData(['channel-monitor', '24h'])).toBeDefined();
    });
    expect(router.lastCall('/api/v1/public/channel-monitor')?.searchParams.get('range')).toBe('24h');

    // Invalid range falls back to 3h
    window.history.replaceState(null, '', '/status?range=invalid');
    const qcStatusFallback = createPrefetchQc();
    prefetchRouteData(qcStatusFallback, 'status');
    await vi.waitFor(() => {
      expect(qcStatusFallback.getQueryData(['channel-monitor', '3h'])).toBeDefined();
    });

    // 2. me-usage with ?tab=errors&err_page=3 -> prefetches member-errors (range=7d, page=3) alongside usage & keys for live tab badges
    setStoredToken('tok-url-prefetch');
    const member = createMemberUser();
    window.history.replaceState(null, '', '/usage?tab=errors&err_page=3');
    router.clearCalls();
    const qcErr = createPrefetchQc();
    prefetchRouteData(qcErr, 'me-usage', member);
    await vi.waitFor(() => {
      expect(qcErr.getQueryData(['member-errors', 3, '7d', '', '', '', '', '', ''])).toBeDefined();
    });
    expect(router.callsFor('/api/v1/me/errors')).toHaveLength(1);
    expect(router.lastCall('/api/v1/me/errors')?.searchParams.get('page')).toBe('3');
    expect(router.lastCall('/api/v1/me/errors')?.searchParams.get('range')).toBe('7d');
    expect(router.callsFor('/api/v1/me/usage')).toHaveLength(1);

    // 3. me-usage with ?range=30d&page=2 -> prefetches matching queryKey & URL for both tabs
    window.history.replaceState(null, '', '/usage?range=30d&page=2');
    router.clearCalls();
    const qcUsage = createPrefetchQc();
    prefetchRouteData(qcUsage, 'me-usage', member);
    await vi.waitFor(() => {
      expect(qcUsage.getQueryData(['member-usage', 2, '30d', '', '', '', 'all'])).toBeDefined();
      expect(qcUsage.getQueryData(['member-errors', 1, '30d', '', '', '', '', '', ''])).toBeDefined();
    });
    const lastUsage = router.lastCall('/api/v1/me/usage');
    expect(lastUsage?.searchParams.get('range')).toBe('30d');
    expect(lastUsage?.searchParams.get('page')).toBe('2');
    expect(router.lastCall('/api/v1/me/errors')?.searchParams.get('range')).toBe('30d');

    // 4. FE-02: abortAllPrefetches() aborts in-flight private prefetch signal, and token switch discards late response
    window.history.replaceState(null, '', '/');
    let capturedSignal: AbortSignal | null | undefined;
    let resolveInFlight!: (res: Response) => void;
    router.get('/api/v1/admin/overview', (ctx) => {
      capturedSignal = ctx.init?.signal;
      return new Promise<Response>((r) => {
        resolveInFlight = r;
      });
    });

    const qcAbort = createPrefetchQc();
    setStoredToken('tok-account-A');
    prefetchRouteData(qcAbort, 'admin-overview', createAdminUser());
    await vi.waitFor(() => expect(capturedSignal).toBeDefined());
    expect(capturedSignal?.aborted).toBe(false);

    // Simulate logout -> abortAllPrefetches aborts in-flight request
    abortAllPrefetches();
    expect(capturedSignal?.aborted).toBe(true);
    resolveInFlight(
      new Response(JSON.stringify({ stale: true }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    await vi.waitFor(() => {
      expect(qcAbort.getQueryState(['admin-overview'])?.fetchStatus).toBe('idle');
    });
    expect(qcAbort.getQueryData(['admin-overview'])).toBeUndefined();

    // CR Nit-2: New session prefetch after abortAllPrefetches() receives a fresh non-aborted signal and populates cache
    let newSessionSignal: AbortSignal | null | undefined;
    router.get('/api/v1/admin/overview', (ctx) => {
      newSessionSignal = ctx.init?.signal;
      return { freshSession: true };
    });
    const qcFresh = createPrefetchQc();
    setStoredToken('tok-account-new-session');
    prefetchRouteData(qcFresh, 'admin-overview', createAdminUser());
    await vi.waitFor(() => {
      expect(qcFresh.getQueryData(['admin-overview'])).toEqual({ freshSession: true });
    });
    expect(newSessionSignal?.aborted).toBe(false);

    // Token switch without aborting signal still discards stale response before caching
    let resolveSwitched!: (res: Response) => void;
    router.get('/api/v1/admin/overview', () => new Promise<Response>((r) => {
      resolveSwitched = r;
    }));
    const qcSwitch = createPrefetchQc();
    setStoredToken('tok-account-A2');
    prefetchRouteData(qcSwitch, 'admin-overview', createAdminUser());
    await vi.waitFor(() => expect(resolveSwitched).toBeDefined());
    setStoredToken('tok-account-B2');
    resolveSwitched(
      new Response(JSON.stringify({ poisoned: true }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    await vi.waitFor(() => {
      expect(qcSwitch.getQueryState(['admin-overview'])?.fetchStatus).toBe('idle');
    });
    expect(qcSwitch.getQueryData(['admin-overview'])).toBeUndefined();

    // 5. admin-logs URL deep-link tab prefetch (?tab=errors and ?tab=audit avoid 5 unused usage-tab requests)
    router.get('/api/v1/admin/errors', () => ({ items: [], total: 0 }));
    router.get('/api/v1/admin/audit-logs', () => ({ items: [], total: 0 }));
    router.get('/api/v1/admin/usage', () => ({ items: [], total: 0 }));
    router.get('/api/v1/admin/users', () => ({ users: [] }));
    router.get('/api/v1/admin/groups', () => ({ groups: [] }));
    router.get('/api/v1/admin/keys', () => ({ keys: [] }));
    router.get('/api/v1/admin/accounts', () => ({ accounts: [] }));

    setStoredToken('tok-admin-logs-tab');
    window.history.replaceState(null, '', '/admin/logs?tab=errors');
    router.clearCalls();
    const qcAdminErr = createPrefetchQc();
    prefetchRouteData(qcAdminErr, 'admin-logs', createAdminUser());
    await vi.waitFor(() => {
      expect(qcAdminErr.getQueryData(['admin-errors', 1, '7d', '', '', '', ''])).toEqual({
        items: [],
        total: 0,
      });
    });
    expect(router.callsFor('/api/v1/admin/errors')).toHaveLength(1);
    expect(router.callsFor('/api/v1/admin/usage')).toHaveLength(0);
    expect(router.callsFor('/api/v1/admin/users')).toHaveLength(0);

    window.history.replaceState(null, '', '/admin/logs?tab=audit');
    router.clearCalls();
    const qcAdminAudit = createPrefetchQc();
    prefetchRouteData(qcAdminAudit, 'admin-logs', createAdminUser());
    await vi.waitFor(() => {
      expect(qcAdminAudit.getQueryData(['admin-audit', 1, ''])).toEqual({ items: [], total: 0 });
    });
    expect(router.callsFor('/api/v1/admin/audit-logs')).toHaveLength(1);
    expect(router.callsFor('/api/v1/admin/usage')).toHaveLength(0);

    window.history.replaceState(null, '', '/admin/logs?tab=other');
    router.clearCalls();
    const qcAdminUsage = createPrefetchQc();
    prefetchRouteData(qcAdminUsage, 'admin-logs', createAdminUser());
    await vi.waitFor(() => {
      expect(qcAdminUsage.getQueryData(['admin-usage', 1, '7d', '', '', '', '', '', '', 'all'])).toBeDefined();
    });
    expect(router.callsFor('/api/v1/admin/usage')).toHaveLength(1);
    window.history.replaceState(null, '', '/');
  });

  it('swallows backend 500 errors during prefetch without throwing', async () => {
    const loaderKeys = Object.keys(pageLoaders) as Array<keyof typeof pageLoaders>;
    for (const k of loaderKeys) {
      vi.spyOn(pageLoaders, k).mockImplementation(() => Promise.resolve({} as never));
    }
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: () => ({ status: 500, body: { error: { code: 'BOOM', message: 'fail' } } }),
      },
    ]);
    setStoredToken('tok-err-prefetch');
    const qc = createPrefetchQc();
    expect(() => prefetchRouteData(qc, 'admin-overview', createAdminUser())).not.toThrow();
    await vi.waitFor(() => {
      expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(1);
    });
    expect(qc.getQueryData(['admin-overview'])).toBeUndefined();
  });

  it('resolves all 14 real pageLoaders dynamic imports to valid React page exports', async () => {
    const loaded = await Promise.all([
      pageLoaders.status(),
      pageLoaders.login(),
      pageLoaders.register(),
      pageLoaders.onboarding(),
      pageLoaders.memberDashboard(),
      pageLoaders.memberKeys(),
      pageLoaders.memberUsage(),
      pageLoaders.profile(),
      pageLoaders.teamPortal(),
      pageLoaders.adminOverview(),
      pageLoaders.adminTeamsUsers(),
      pageLoaders.adminKeysGroupsProxies(),
      pageLoaders.adminAccounts(),
      pageLoaders.adminSettingsLogs(),
    ]);
    expect(typeof loaded[0].StatusPage).toBe('function');
    expect(typeof loaded[1].LoginPage).toBe('function');
    expect(typeof loaded[2].RegisterPage).toBe('function');
    expect(typeof loaded[3].OnboardingTeamPage).toBe('function');
    expect(typeof loaded[4].MemberDashboardPage).toBe('function');
    expect(typeof loaded[5].MemberKeysPage).toBe('function');
    expect(typeof loaded[6].MemberUsageErrorsPage).toBe('function');
    expect(typeof loaded[7].ProfilePage).toBe('function');
    expect(typeof loaded[8].TeamPortalPage).toBe('function');
    expect(typeof loaded[9].AdminOverviewPage).toBe('function');
    expect(typeof loaded[10].AdminTeamsUsersPage).toBe('function');
    expect(typeof loaded[11].AdminKeysGroupsProxiesPage).toBe('function');
    expect(typeof loaded[12].AdminAccountsPage).toBe('function');
    expect(typeof loaded[13].AdminSettingsLogsPage).toBe('function');
  });
});
