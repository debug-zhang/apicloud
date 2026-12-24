import { describe, expect, it } from 'vitest';
import teamPortalSource from '../pages/TeamPortalPage.tsx?raw';
import { deriveErrorViewState } from '../components/PulseMatrix';
import { pulseColorVar, sortAccountsByHealth, sortApiKeysByUsage } from '../utils/format';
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

  it('sorts API keys by 5h > 1d > 7d consumption descending', () => {
    const mk = (id: number, u5: string, u1: string, u7: string): ApiKeyItem => ({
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
      usage_5h: u5,
      usage_1d: u1,
      usage_7d: u7,
      last_used_at: null,
      created_at: new Date().toISOString(),
    });

    const sorted = sortApiKeysByUsage([
      mk(1, '0', '10', '100'),
      mk(2, '5', '5', '5'),
      mk(3, '0', '20', '20'),
      mk(4, '0', '10', '200'),
    ]);
    expect(sorted.map((k) => k.id)).toEqual([2, 3, 4, 1]);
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
});
