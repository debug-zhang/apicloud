export class ApiError extends Error {
  status: number;
  code: string;
  details?: unknown;

  constructor(status: number, code: string, message: string, details?: unknown) {
    super(message);
    this.status = status;
    this.code = code;
    this.details = details;
  }
}

const TOKEN_KEY = 'apicloud_token_v1';
const SNAP_PREFIX = 'apicloud_snap_v1:';
const PUBLIC_SNAP_PREFIX = 'apicloud_snap_v1:channel-monitor:';
const SESSION_INVALID_401_CODES = new Set([
  'AUTH_REQUIRED',
  'INVALID_AUTH_SCHEME',
  'INVALID_TOKEN',
  'USER_NOT_FOUND',
  'HTTP_401',
]);

let unauthorizedHandler: (() => void) | null = null;
let unauthorizedPending = false;

export function registerUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

export function shouldRetryQuery(failureCount: number, error: unknown): boolean {
  if (
    error instanceof ApiError &&
    (error.status === 401 || error.status === 403 || error.status === 404)
  ) {
    return false;
  }
  return failureCount < 1;
}

export function getTokenFingerprint(token: string | null = getStoredToken()): string | null {
  if (!token) return null;
  const trimmed = token.trim();
  if (!trimmed) return null;
  return `${trimmed.length}:${trimmed.slice(-16)}`;
}

export function getStoredToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

export function setStoredToken(token: string | null): void {
  try {
    if (token) {
      localStorage.setItem(TOKEN_KEY, token);
    } else {
      localStorage.removeItem(TOKEN_KEY);
    }
  } catch {
    // ignore storage failures in private browsing
  }
}

const ERROR_CODE_ZH: Record<string, string> = {
  FORBIDDEN_PROXY_HOST: '代理主机不能指向本机回环、私网、CGNAT 或内网元数据地址',
  INVALID_PROXY_PORT: '代理端口必须在 1–65535 之间',
  INVALID_PROXY_PROTOCOL: '代理协议仅支持 http、https、socks5 或 socks5h',
  PROXY_HOST_DNS_TIMEOUT: '代理域名 DNS 解析超时，请检查域名是否可正常解析',
  PROXY_HOST_UNRESOLVABLE: '代理域名无法解析出公网 IP 地址',
  PROXY_IN_USE: '该代理仍绑定有活跃账号，请先解除账号绑定后再删除',
  INVALID_CREDENTIALS: '邮箱或密码不正确',
  USER_DISABLED: '当前账号已被管理员停用，无法登录',
  EMAIL_DOMAIN_NOT_ALLOWED: '该邮箱域名不在允许注册的白名单范围内',
  EMAIL_ALREADY_REGISTERED: '该邮箱已注册过账号，请直接登录',
  OTP_REQUIRED: '请先获取 6 位邮箱验证码',
  OTP_INVALID: '邮箱验证码不正确，请重新核对',
  OTP_EXPIRED: '邮箱验证码已过期或已使用，请重新获取',
  OTP_USED: '该验证码已被使用，请重新获取',
  OTP_MAX_ATTEMPTS: '验证码错误次数过多，请重新获取',
  LOGIN_RATE_LIMITED: '登录尝试过于频繁，请稍后再试',
  OTP_RATE_LIMITED: '验证码发送过于频繁，请 60 秒后再试',
  TEAM_REQUIRED: '请先加入已激活的团队后再创建 API Key',
  TEAM_NOT_FOUND: '目标团队不存在或已被删除',
  ALREADY_IN_TEAM: '您已加入团队，无需重复提交',
  SAME_TEAM: '您当前已在该团队中',
  TEAM_CLOSED: '目标团队已关闭自助加入',
  INVALID_JOIN_CODE: '团队邀请码不正确',
  GROUP_NOT_FOUND: '目标路由分组不存在或已被删除',
  GROUP_NOT_ALLOWED: '所选路由池未分配给当前团队',
  INVALID_KEY_NAME: 'API Key 名称长度需在 1–80 个字符之间',
  INVALID_USERNAME: '展示名称长度需在 1–64 个字符之间',
  INVALID_ROLE: '无效的系统角色',
  CANNOT_DEMOTE_SELF: '不能取消自己的超级管理员权限',
  CANNOT_DISABLE_SELF: '不能停用自己的超级管理员账号',
  CANNOT_DELETE_SELF: '不能删除当前登录的管理员账号',
  USER_NOT_FOUND: '目标用户不存在或已被删除',
  LAST_ADMIN_REQUIRED: '系统必须至少保留一位活跃的超级管理员',
  WEAK_PASSWORD: '新密码长度需在 8–128 个字符之间',
  WRONG_PASSWORD: '当前密码不正确',
  SMTP_NOT_CONFIGURED: '系统暂未配置发信服务，请联系管理员',
};

export async function apiFetch<T>(
  path: string,
  options: RequestInit & { skipAuth?: boolean } = {},
): Promise<T> {
  const headers = new Headers(options.headers);
  if (!headers.has('Content-Type') && options.body && !(options.body instanceof FormData)) {
    headers.set('Content-Type', 'application/json');
  }
  if (!options.skipAuth) {
    const token = getStoredToken();
    if (token) {
      headers.set('Authorization', `Bearer ${token}`);
    }
  }

  const res = await fetch(path, { ...options, headers });
  const contentType = res.headers.get('content-type') || '';
  const isJson = contentType.includes('application/json');
  const payload = isJson ? await res.json().catch(() => null) : await res.text().catch(() => '');

  if (!res.ok) {
    const errObj =
      payload && typeof payload === 'object'
        ? (payload as Record<string, unknown>).error ?? payload
        : null;
    const rec = errObj && typeof errObj === 'object' ? (errObj as Record<string, unknown>) : {};
    const code = String(rec.code || `HTTP_${res.status}`);
    const rawMessage = String(rec.message || (typeof payload === 'string' && payload) || res.statusText);
    const message = ERROR_CODE_ZH[code] ?? rawMessage;
    if (res.status === 401 && !options.skipAuth && SESSION_INVALID_401_CODES.has(code)) {
      setStoredToken(null);
      if (unauthorizedHandler && !unauthorizedPending) {
        unauthorizedPending = true;
        try {
          unauthorizedHandler();
        } finally {
          queueMicrotask(() => {
            unauthorizedPending = false;
          });
        }
      }
    }
    throw new ApiError(res.status, code, message, payload);
  }

  return payload as T;
}

export function saveSnapshot<T>(key: string, data: T): void {
  try {
    localStorage.setItem(
      `${SNAP_PREFIX}${key}`,
      JSON.stringify({ ts: Date.now(), data }),
    );
  } catch {
    // ignore quota errors
  }
}

export function loadSnapshotWithMeta<T>(
  key: string,
  maxAgeMs = 120_000,
): { data: T; ts: number } | undefined {
  try {
    const raw = localStorage.getItem(`${SNAP_PREFIX}${key}`);
    if (!raw) return undefined;
    const parsed = JSON.parse(raw) as { ts?: unknown; data?: T };
    if (typeof parsed.ts !== 'number' || parsed.data === undefined) return undefined;
    if (Date.now() - parsed.ts > maxAgeMs) return undefined;
    return { data: parsed.data, ts: parsed.ts };
  } catch {
    return undefined;
  }
}

export function loadSnapshot<T>(key: string, maxAgeMs = 120_000): T | undefined {
  return loadSnapshotWithMeta<T>(key, maxAgeMs)?.data;
}

export function clearPrivateSnapshots(): void {
  try {
    const toRemove: string[] = [];
    for (let i = 0; i < localStorage.length; i += 1) {
      const k = localStorage.key(i);
      if (k && k.startsWith(SNAP_PREFIX) && !k.startsWith(PUBLIC_SNAP_PREFIX)) {
        toRemove.push(k);
      }
    }
    for (const k of toRemove) {
      localStorage.removeItem(k);
    }
  } catch {
    // ignore storage failures
  }
}
