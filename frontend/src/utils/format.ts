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
  if (num > 0 && digits === 2 && num < 0.01) return '<$0.01';
  return `$${num.toFixed(digits)}`;
}

/**
 * Clean USD quota formatter: strips ugly PostgreSQL 8-decimal trailing zeros
 * (e.g. `100.00000000` -> `$100`, `0.50000000` -> `$0.5`, `null` -> `∞`).
 */
export function formatQuotaUsd(value: number | string | null | undefined): string {
  if (value === null || value === undefined || value === '') return '∞';
  const num = toNum(value, Number.NaN);
  if (!Number.isFinite(num)) return '—';
  if (Math.abs(num - Math.round(num)) < 1e-6) return `$${Math.round(num)}`;
  return `$${Number(num.toFixed(4))}`;
}

export function formatMultiplier(value: number | string | null | undefined, fallback = '1x'): string {
  const num = toNum(value, Number.NaN);
  if (!Number.isFinite(num)) return fallback;
  return `${Number(num.toFixed(4))}x`;
}

export function formatCompactNumber(n: number | null | undefined): string {
  if (n === null || n === undefined || !Number.isFinite(n)) return '—';
  const sign = n < 0 ? '-' : '';
  const abs = Math.abs(n);
  if (abs >= 1_000_000) return `${sign}${(abs / 1_000_000).toFixed(2)}M`;
  if (abs >= 1_000) return `${sign}${(abs / 1_000).toFixed(1)}K`;
  return `${sign}${Math.round(abs)}`;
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

export function formatExactTime(iso: string | null | undefined): string {
  if (!iso) return '—';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });
}

export function formatRelativeTime(iso: string | null | undefined): string {
  if (!iso) return '—';
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return iso;
  const diffSec = Math.floor((Date.now() - ts) / 1000);
  if (diffSec < 0) {
    const futureSec = Math.abs(diffSec);
    if (futureSec < 10) return '即将';
    if (futureSec < 60) return `${futureSec} 秒后`;
    if (futureSec < 3600) return `${Math.floor(futureSec / 60)} 分钟后`;
    if (futureSec < 86400) return `${Math.floor(futureSec / 3600)} 小时后`;
    return `${Math.floor(futureSec / 86400)} 天后`;
  }
  if (diffSec < 10) return '刚刚';
  if (diffSec < 60) return `${diffSec} 秒前`;
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)} 分钟前`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)} 小时前`;
  return `${Math.floor(diffSec / 86400)} 天前`;
}

export function formatResetCountdown(iso: string | null | undefined): string {
  if (!iso) return '';
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return '';
  const remSec = Math.floor((ts - Date.now()) / 1000);
  if (remSec <= 0) return '现在';
  const days = Math.floor(remSec / 86400);
  const hours = Math.floor((remSec % 86400) / 3600);
  const mins = Math.floor((remSec % 3600) / 60);
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${mins}m`;
  return `${Math.max(1, mins)}m`;
}

export interface SubscriptionExpiryBadge {
  label: string;
  tone: 'normal' | 'warn' | 'expired';
}

export interface ProxyExpiryBadge {
  exactTime: string;
  badgeText: string;
  tone: 'normal' | 'warn' | 'urgent' | 'expired';
  remainingMs: number;
}

export function formatProxyExpiry(
  iso: string | null | undefined,
  warnDays = 7,
  nowMs = Date.now(),
): ProxyExpiryBadge | null {
  if (!iso) return null;
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return null;
  const exactTime = formatExactTime(iso);
  const remainingMs = ts - nowMs;
  const DAY_MS = 86_400_000;
  const HOUR_MS = 3_600_000;
  if (remainingMs <= 0) {
    const expiredDays = Math.floor(Math.abs(remainingMs) / DAY_MS);
    return {
      exactTime,
      badgeText: expiredDays >= 1 ? `已过期 ${expiredDays} 天` : '已过期',
      tone: 'expired',
      remainingMs,
    };
  }
  const safeWarnDays = Number.isFinite(warnDays) && warnDays >= 1 ? Math.floor(warnDays) : 7;
  if (remainingMs < DAY_MS) {
    const hours = Math.max(1, Math.ceil(remainingMs / HOUR_MS));
    return {
      exactTime,
      badgeText: `${hours} 小时后到期`,
      tone: 'urgent',
      remainingMs,
    };
  }
  const days = Math.ceil(remainingMs / DAY_MS);
  const urgentThreshold = Math.min(3, safeWarnDays);
  if (days <= urgentThreshold) {
    return {
      exactTime,
      badgeText: `${days} 天后到期`,
      tone: 'urgent',
      remainingMs,
    };
  }
  if (days <= safeWarnDays) {
    return {
      exactTime,
      badgeText: `${days} 天后到期`,
      tone: 'warn',
      remainingMs,
    };
  }
  return {
    exactTime,
    badgeText: `剩余 ${days} 天`,
    tone: 'normal',
    remainingMs,
  };
}

export function isoToDatetimeLocalInput(iso: string | null | undefined): string {
  if (!iso) return '';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '';
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${String(d.getFullYear()).padStart(4, '0')}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function datetimeLocalInputToIso(raw: string | null | undefined): string | null | undefined {
  const trimmed = (raw ?? '').trim();
  if (!trimmed) return null;
  const d = new Date(trimmed);
  if (Number.isNaN(d.getTime())) return undefined;
  return d.toISOString();
}

export function addDaysToDatetimeLocal(
  currentRaw: string | null | undefined,
  days: number,
  nowMs = Date.now(),
): string {
  const parsedExisting = currentRaw?.trim() ? Date.parse(currentRaw.trim()) : Number.NaN;
  const baseMs = Number.isFinite(parsedExisting) && parsedExisting > nowMs ? parsedExisting : nowMs;
  return isoToDatetimeLocalInput(new Date(baseMs + days * 86_400_000).toISOString());
}

export function formatSubscriptionExpiry(
  iso: string | null | undefined,
): SubscriptionExpiryBadge | null {
  if (!iso) return null;
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return null;
  const now = new Date();
  const remSec = Math.floor((ts - now.getTime()) / 1000);
  const d = new Date(ts);
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  const dateShort =
    d.getFullYear() !== now.getFullYear() ? `${d.getFullYear()}/${mm}/${dd}` : `${mm}/${dd}`;
  if (remSec <= 0) {
    return { label: `订阅已到期 (${dateShort})`, tone: 'expired' };
  }
  const days = Math.ceil(remSec / 86400);
  if (days <= 1) {
    const hours = Math.max(1, Math.ceil(remSec / 3600));
    return { label: `订阅至 ${dateShort} · 剩 ${hours} 小时`, tone: 'warn' };
  }
  return {
    label: `订阅至 ${dateShort} · 剩 ${days} 天`,
    tone: days <= 7 ? 'warn' : 'normal',
  };
}

export function formatCreditsBalance(
  credits: number | null | undefined,
  unlimited?: boolean | null,
): string {
  if (unlimited) return '∞';
  if (credits === null || credits === undefined || !Number.isFinite(credits)) return '—';
  if (Math.abs(credits - Math.round(credits)) < 1e-6) return String(Math.round(credits));
  return String(Number(credits.toFixed(2)));
}

export function parseLimit(val: string | number | null | undefined): number | null {
  if (val === null || val === undefined || val === '') return null;
  const n = typeof val === 'string' ? Number(val) : val;
  return Number.isFinite(n) ? n : null;
}

/** Unclamped ratio (can exceed 1.0 when overdrawn) for accurate text & ARIA reporting (R2-176). */
export function quotaRawRatio(used: number | string, limit: number | null): number {
  if (limit === null) return 0;
  if (limit <= 0) return 1;
  return Math.max(0, toNum(used, 0) / limit);
}

/** Clamped [0, 1] ratio for visual progress bar width. */
export function quotaRatio(used: number | string, limit: number | null): number {
  return Math.min(1, quotaRawRatio(used, limit));
}

/**
 * 3-tier account sorting matching backend & ops panel (null-safe, R2-175):
 *   Tier 0: active / quota_paused
 *   Tier 1: rate_limited / overloaded / temp_unschedulable / error
 *   Tier 2: disabled / paused / inactive_or_expired / schedulable_off
 */
export function accountSortTier(status: string | null | undefined): number {
  const s = (status ?? '').trim().toLowerCase();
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

/**
 * Clipboard copy helper with automatic fallback for non-HTTPS LAN deployments (R2-164).
 */
export async function copyToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // fall through to textarea execCommand fallback
    }
  }
  if (typeof document === 'undefined') return false;
  try {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.top = '-9999px';
    ta.style.left = '-9999px';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.focus();
    ta.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}

export interface ParsedQuickProxy {
  name: string;
  protocol: 'http' | 'https' | 'socks5' | 'socks5h';
  host: string;
  port: number;
  username: string | null;
  password: string | null;
}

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

/** Detect obvious private/loopback/reserved IP literals to warn before backend SSRF rejection (R2-177). */
export function isLikelyPrivateOrReservedHost(host: string): boolean {
  const h = host.trim().toLowerCase().replace(/^\[|\]$/g, '');
  if (!h) return true;
  if (
    h === 'localhost' ||
    h.endsWith('.localhost') ||
    h.endsWith('.local') ||
    h.endsWith('.internal') ||
    !h.includes('.') && !h.includes(':')
  ) {
    return true;
  }
  const v4 = h.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (v4) {
    const [a, b, c] = [Number(v4[1]), Number(v4[2]), Number(v4[3])];
    if (
      a === 0 ||
      a === 10 ||
      a === 127 ||
      (a === 100 && b >= 64 && b <= 127) ||
      (a === 169 && b === 254) ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168) ||
      (a === 192 && b === 0 && c === 2) ||
      (a === 198 && (b === 18 || b === 19)) ||
      (a === 198 && b === 51 && c === 100) ||
      (a === 203 && b === 0 && c === 113) ||
      a >= 224
    ) {
      return true;
    }
  }
  if (
    h === '::1' ||
    h === '::' ||
    h.startsWith('fc') ||
    h.startsWith('fd') ||
    h.startsWith('fe80') ||
    h.startsWith('2001:db8') ||
    h.startsWith('::ffff:127.') ||
    h.startsWith('::ffff:10.') ||
    h.startsWith('::ffff:192.168.')
  ) {
    return true;
  }
  return false;
}

export function parseQuickProxyLines(text: string): {
  valid: ParsedQuickProxy[];
  errors: Array<{ line: number; raw: string; reason: string }>;
  warnings: Array<{ line: number; raw: string; reason: string }>;
} {
  const valid: ParsedQuickProxy[] = [];
  const errors: Array<{ line: number; raw: string; reason: string }> = [];
  const warnings: Array<{ line: number; raw: string; reason: string }> = [];
  const allowedProtocols = new Set(['http', 'https', 'socks5', 'socks5h']);

  const lines = text.split(/\r?\n/);
  lines.forEach((orig, idx) => {
    const trimmed = orig.trim();
    if (!trimmed || trimmed.startsWith('#')) return;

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

      let authority = m[2];
      // First check if authority starts directly with host:port (no userinfo, even if path contains '@', R2-115).
      const directHostPort = authority.match(
        /^(\[[^\]]+\]:\d{1,5}|[^/?#@:]+:\d{1,5})(?:[/?#].*)?$/,
      );
      const userinfoAuthority = directHostPort
        ? null
        : authority.match(/^(.+)@(\[[^\]]+\]:\d{1,5}|[^/?#@:]+:\d{1,5})(?:[/?#].*)?$/);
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
      } else if (directHostPort) {
        authority = directHostPort[1];
      } else {
        authority = authority.split(/[/?#]/, 1)[0];
      }
      const hostPort = authority.trim();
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
        if (lastColon <= 0 || hostPort.indexOf(':') !== lastColon) {
          errors.push({ line: idx + 1, raw: trimmed, reason: '缺少端口或未用方括号包裹 IPv6 地址' });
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
      // Guard against unbracketed raw IPv6 addresses (e.g. `2001:db8::1`, R2-115)
      if (parts.length === 2) {
        host = parts[0].trim();
        port = parseStrictPort(parts[1]);
      } else if (parts.length >= 4 && !body.includes('::') && /^\d{1,5}$/.test(parts[1].trim())) {
        host = parts[0].trim();
        port = parseStrictPort(parts[1]);
        username = parts[2].trim() || null;
        password = parts.slice(3).join(':') || null;
      } else {
        errors.push({
          line: idx + 1,
          raw: trimmed,
          reason: '格式无效（IPv6 地址请用 [ipv6]:端口 格式）',
        });
        return;
      }
    }

    if (!host || /\s/.test(host) || !Number.isInteger(port) || port < 1 || port > 65535) {
      errors.push({ line: idx + 1, raw: trimmed, reason: '主机或端口无效 (1–65535)' });
      return;
    }

    const hostLabel = host.includes(':') ? `[${host}]` : host;
    const rawName = customAlias || `${protocol}-${hostLabel}:${port}`;
    // Enforce backend <=100 char limit for proxy name (R2-115)
    if (rawName.length > 100) {
      errors.push({ line: idx + 1, raw: trimmed, reason: '代理名称长度超过 100 个字符上限' });
      return;
    }
    if (isLikelyPrivateOrReservedHost(host)) {
      warnings.push({
        line: idx + 1,
        raw: trimmed,
        reason: `主机 ${host} 疑似内网/保留地址，可能被服务端 SSRF 策略拦截`,
      });
    }
    valid.push({ name: rawName, protocol, host, port, username, password });
  });

  return { valid, errors, warnings };
}
