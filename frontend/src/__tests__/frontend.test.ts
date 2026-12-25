import { describe, expect, it } from 'vitest';
import teamPortalSource from '../pages/TeamPortalPage.tsx?raw';
import { deriveErrorViewState } from '../components/PulseMatrix';
import {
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
});
