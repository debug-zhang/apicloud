import type { AccountItem, ApiKeyItem } from '../types';

export function toNum(value: number | string | null | undefined, fallback = 0): number {
  if (value === null || value === undefined || value === '') return fallback;
  const n = typeof value === 'string' ? Number(value) : value;
  return Number.isFinite(n) ? n : fallback;
}

export function formatUsd(value: number | string | null | undefined, digits = 2): string {
  if (value === null || value === undefined || value === '') return '∞';
  const num = toNum(value, Number.NaN);
  if (!Number.isFinite(num)) return '—';
  return `$${num.toFixed(digits)}`;
}

/**
 * Clean USD quota formatter: strips ugly PostgreSQL 8-decimal trailing zeros
 * (e.g. `100.00000000` -> `$100`, `0.50000000` -> `$0.50`, `null` -> `∞`).
 */
export function formatQuotaUsd(value: number | string | null | undefined): string {
  if (value === null || value === undefined || value === '') return '∞';
  const num = toNum(value, Number.NaN);
  if (!Number.isFinite(num)) return '—';
  if (Math.abs(num - Math.round(num)) < 1e-6) return `$${Math.round(num)}`;
  return `$${Number(num.toFixed(4))}`;
}

export function formatCompactNumber(n: number | null | undefined): string {
  if (n === null || n === undefined || !Number.isFinite(n)) return '—';
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}K`;
  return String(Math.round(n));
}

export function formatPct(rate: number | null | undefined, digits = 1): string {
  if (rate === null || rate === undefined || !Number.isFinite(rate)) return '—';
  return `${(rate * 100).toFixed(digits)}%`;
}

export function formatDurationMs(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms)) return '—';
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`;
  return `${Math.round(ms)}ms`;
}

export function formatRelativeTime(iso: string | null | undefined): string {
  if (!iso) return '—';
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return iso;
  const diffSec = Math.floor((Date.now() - ts) / 1000);
  if (diffSec < 60) return `${Math.max(0, diffSec)}s ago`;
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
  return `${Math.floor(diffSec / 86400)}d ago`;
}

export function parseLimit(val: string | number | null | undefined): number | null {
  if (val === null || val === undefined || val === '') return null;
  const n = typeof val === 'string' ? Number(val) : val;
  return Number.isFinite(n) ? n : null;
}

export function quotaRatio(used: number | string, limit: number | null): number {
  if (limit === null) return 0;
  if (limit <= 0) return 1;
  return Math.min(1, Math.max(0, toNum(used, 0) / limit));
}

/**
 * 3-tier account sorting matching backend & srecloud ops panel:
 *   Tier 0: active / quota_paused
 *   Tier 1: rate_limited / overloaded / temp_unschedulable / error
 *   Tier 2: disabled / paused / schedulable_off
 * Within tier: 7d usage DESC -> name ASC
 */
export function accountSortTier(status: string): number {
  const s = status.toLowerCase();
  if (s === 'active' || s === 'normal' || s === 'quota_paused') return 0;
  if (s === 'rate_limited' || s === 'overloaded' || s === 'temp_unschedulable' || s === 'error') {
    return 1;
  }
  return 2;
}

export function sortAccountsByHealth(accounts: AccountItem[]): AccountItem[] {
  return [...accounts].sort((a, b) => {
    const ta = typeof a.sort_tier === 'number' ? a.sort_tier : accountSortTier(a.runtime_status);
    const tb = typeof b.sort_tier === 'number' ? b.sort_tier : accountSortTier(b.runtime_status);
    if (ta !== tb) return ta - tb;
    const u7a = a.usage_7d_percent ?? 0;
    const u7b = b.usage_7d_percent ?? 0;
    if (u7b !== u7a) return u7b - u7a;
    return a.name.localeCompare(b.name);
  });
}

/**
 * 1d > 7d consumption sort for API Keys (descending usage priority).
 */
export function sortApiKeysByUsage(keys: ApiKeyItem[]): ApiKeyItem[] {
  return [...keys].sort((a, b) => {
    const u1 = toNum(b.usage_1d) - toNum(a.usage_1d);
    if (u1 !== 0) return u1;
    const u7 = toNum(b.usage_7d) - toNum(a.usage_7d);
    if (u7 !== 0) return u7;
    return a.id - b.id;
  });
}

export function pulseColorVar(score: number | null, state: string): string {
  if (state === 'gap') return 'var(--hc-gap)';
  if (state === 'empty' || score === null || !Number.isFinite(score)) return 'var(--hc-empty)';
  const bucket = Math.min(10, Math.max(0, Math.round(score / 10)));
  return `var(--hc-${bucket})`;
}
