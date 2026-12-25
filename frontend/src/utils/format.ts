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
  if (diffSec < 0) return '刚刚';
  if (diffSec < 10) return '刚刚';
  if (diffSec < 60) return `${diffSec} 秒前`;
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)} 分钟前`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)} 小时前`;
  return `${Math.floor(diffSec / 86400)} 天前`;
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

export interface ParsedQuickProxy {
  name: string;
  protocol: 'http' | 'https' | 'socks5' | 'socks5h';
  host: string;
  port: number;
  username: string | null;
  password: string | null;
}

/**
 * Parse multi-line quick proxy input:
 * - `socks5://user:pass@192.168.1.1:1080`
 * - `socks5h://user:pass@192.168.1.1:1080`
 * - `http://192.168.1.1:8080`
 * - `https://user:pass@proxy.example.com:443`
 * - `192.168.1.1:8080` or `192.168.1.1:8080:user:pass` (defaults to http)
 * Optional trailing `#alias` sets custom proxy name.
 */
function safeDecodeUriComponent(raw: string): string | null {
  try {
    return decodeURIComponent(raw);
  } catch {
    return null;
  }
}

function parseStrictPort(raw: string): number {
  const s = raw.trim();
  if (!/^\d{1,5}$/.test(s)) return Number.NaN;
  return Number(s);
}

export function parseQuickProxyLines(text: string): {
  valid: ParsedQuickProxy[];
  errors: Array<{ line: number; raw: string; reason: string }>;
} {
  const valid: ParsedQuickProxy[] = [];
  const errors: Array<{ line: number; raw: string; reason: string }> = [];
  const allowedProtocols = new Set(['http', 'https', 'socks5', 'socks5h']);

  const lines = text.split(/\r?\n/);
  lines.forEach((orig, idx) => {
    const trimmed = orig.trim();
    if (!trimmed || trimmed.startsWith('#')) return;

    // Only treat whitespace-preceded `#alias` as trailing alias so passwords containing `#` stay intact (F-049).
    let body = trimmed;
    let customAlias = '';
    const aliasMatch = trimmed.match(/^(.*?)\s+#(.*)$/);
    if (aliasMatch && aliasMatch[1].trim()) {
      body = aliasMatch[1].trim();
      customAlias = aliasMatch[2].trim();
    }
    if (!body) return;

    let protocol: ParsedQuickProxy['protocol'] = 'http';
    let host = '';
    let port = Number.NaN;
    let username: string | null = null;
    let password: string | null = null;

    if (body.includes('://')) {
      const m = body.match(/^([a-zA-Z][a-zA-Z0-9+.-]*):\/\/(.+)$/);
      if (!m) {
        errors.push({ line: idx + 1, raw: trimmed, reason: '协议格式无效' });
        return;
      }
      const protoLower = m[1].toLowerCase();
      if (!allowedProtocols.has(protoLower)) {
        errors.push({ line: idx + 1, raw: trimmed, reason: `不支持的协议: ${protoLower}` });
        return;
      }
      protocol = protoLower as ParsedQuickProxy['protocol'];

      // Anchor authority on the right so URLs without userinfo but with `@` in path (e.g.
      // `http://1.2.3.4:8080/foo@bar`) are never mis-split, while passwords with `/`, `#`, or `@` remain intact (F-049, CR-F-07).
      let authority = m[2];
      const userinfoAuthority = authority.match(/^(.+)@(\[[^\]]+\]:\d{1,5}|[^/?#@]+:\d{1,5})(?:[/?#].*)?$/);
      if (userinfoAuthority) {
        const auth = userinfoAuthority[1];
        authority = userinfoAuthority[2];
        const colonIdx = auth.indexOf(':');
        if (colonIdx !== -1) {
          const decU = safeDecodeUriComponent(auth.slice(0, colonIdx));
          const decP = safeDecodeUriComponent(auth.slice(colonIdx + 1));
          if (decU === null || decP === null) {
            errors.push({ line: idx + 1, raw: trimmed, reason: '用户名或密码包含无效的 URL 百分号编码' });
            return;
          }
          username = decU || null;
          password = decP || null;
        } else {
          const decU = safeDecodeUriComponent(auth);
          if (decU === null) {
            errors.push({ line: idx + 1, raw: trimmed, reason: '用户名包含无效的 URL 百分号编码' });
            return;
          }
          username = decU || null;
        }
      }
      // Strip any path/query suffix ONLY from the host:port authority part (never from password).
      const hostPort = authority.replace(/[/?#].*$/, '').trim();
      if (hostPort.startsWith('[')) {
        const closeBracket = hostPort.indexOf(']');
        if (closeBracket <= 1 || hostPort[closeBracket + 1] !== ':') {
          errors.push({ line: idx + 1, raw: trimmed, reason: 'IPv6 主机或端口格式无效' });
          return;
        }
        host = hostPort.slice(1, closeBracket).trim();
        port = parseStrictPort(hostPort.slice(closeBracket + 2));
      } else {
        const lastColon = hostPort.lastIndexOf(':');
        if (lastColon <= 0) {
          errors.push({ line: idx + 1, raw: trimmed, reason: '缺少端口' });
          return;
        }
        host = hostPort.slice(0, lastColon).trim();
        port = parseStrictPort(hostPort.slice(lastColon + 1));
      }
    } else if (body.startsWith('[')) {
      const closeBracket = body.indexOf(']');
      if (closeBracket <= 1 || body[closeBracket + 1] !== ':') {
        errors.push({ line: idx + 1, raw: trimmed, reason: 'IPv6 主机或端口格式无效' });
        return;
      }
      host = body.slice(1, closeBracket).trim();
      const restParts = body.slice(closeBracket + 2).split(':');
      if (restParts.length === 1) {
        port = parseStrictPort(restParts[0]);
      } else if (restParts.length >= 3) {
        port = parseStrictPort(restParts[0]);
        username = restParts[1].trim() || null;
        password = restParts.slice(2).join(':') || null;
      } else {
        errors.push({ line: idx + 1, raw: trimmed, reason: '格式应为 协议://[用户名:密码@]主机:端口' });
        return;
      }
    } else {
      const parts = body.split(':');
      if (parts.length === 2) {
        host = parts[0].trim();
        port = parseStrictPort(parts[1]);
      } else if (parts.length >= 4) {
        host = parts[0].trim();
        port = parseStrictPort(parts[1]);
        username = parts[2].trim() || null;
        password = parts.slice(3).join(':') || null;
      } else {
        errors.push({ line: idx + 1, raw: trimmed, reason: '格式应为 协议://[用户名:密码@]主机:端口' });
        return;
      }
    }

    if (!host || /\s/.test(host) || !Number.isInteger(port) || port < 1 || port > 65535) {
      errors.push({ line: idx + 1, raw: trimmed, reason: '主机或端口无效 (1–65535)' });
      return;
    }

    const hostLabel = host.includes(':') ? `[${host}]` : host;
    const name = customAlias || `${protocol}-${hostLabel}:${port}`;
    valid.push({ name, protocol, host, port, username, password });
  });

  return { valid, errors };
}
