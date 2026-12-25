import type { UserProfile } from '../types';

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
const AUTH_SNAPSHOT_KEY = 'auth-me';
const AUTH_SNAPSHOT_MAX_AGE_MS = 10 * 60_000;

export const SESSION_INVALID_401_CODES = new Set([
  'AUTH_REQUIRED',
  'INVALID_AUTH_SCHEME',
  'INVALID_TOKEN',
  'USER_NOT_FOUND',
  'HTTP_401',
]);

function isSessionInvalidStatusCode(status: number, code: string): boolean {
  // Backend AuthUser returns HTTP 403 + USER_DISABLED for disabled callers, whereas
  // admin endpoints operating on a disabled target user return HTTP 400 + USER_DISABLED (CR-F-01).
  return (
    (status === 401 && SESSION_INVALID_401_CODES.has(code)) ||
    (status === 403 && code === 'USER_DISABLED')
  );
}

export function isSessionInvalidError(err: unknown): boolean {
  return err instanceof ApiError && isSessionInvalidStatusCode(err.status, err.code);
}

let unauthorizedHandler: (() => void) | null = null;
let unauthorizedPending = false;
const DEFAULT_REQUEST_TIMEOUT_MS = 30_000;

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
  if (token) {
    unauthorizedPending = false;
  }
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
  PROXY_REFERENCED_AS_BACKUP: '该代理正作为其他代理的备用节点引用，请先解除引用',
  PROXY_PROBE_RATE_LIMITED: '代理探测过于频繁，请稍后再试',
  INVALID_CREDENTIALS: '邮箱或密码不正确',
  USER_DISABLED: '当前账号已被管理员停用，无法操作',
  REGISTRATION_DOMAIN_NOT_CONFIGURED: '管理员尚未配置允许注册的企业邮箱域名白名单',
  EMAIL_DOMAIN_NOT_ALLOWED: '该邮箱域名不在允许注册的白名单范围内',
  EMAIL_ALREADY_REGISTERED: '该邮箱已注册过账号，请直接登录',
  OTP_REQUIRED: '请先获取 6 位邮箱验证码',
  OTP_INVALID: '邮箱验证码不正确，请重新核对',
  OTP_EXPIRED: '邮箱验证码已过期或已使用，请重新获取',
  OTP_USED: '该验证码已被使用，请重新获取',
  OTP_MAX_ATTEMPTS: '验证码错误次数过多，请重新获取',
  OTP_COOLDOWN: '验证码发送过于频繁，请 60 秒后再试',
  LOGIN_RATE_LIMITED: '登录尝试过于频繁，请稍后再试',
  REGISTER_RATE_LIMITED: '注册尝试过于频繁，请稍后再试',
  OTP_RATE_LIMITED: '验证码发送过于频繁，请 60 秒后再试',
  TEAM_JOIN_RATE_LIMITED: '加入团队或邀请码校验过于频繁，请稍后再试',
  TEAM_SWITCH_RATE_LIMITED: '切换团队或邀请码校验过于频繁，请稍后再试',
  TEAM_REQUIRED: '请先加入已激活的团队后再创建 API Key',
  TEAM_NOT_FOUND: '目标团队不存在或已被删除',
  ALREADY_IN_TEAM: '您已加入团队，无需重复提交',
  SAME_TEAM: '您当前已在该团队中',
  TEAM_CLOSED: '目标团队已关闭自助加入',
  INVALID_JOIN_CODE: '团队邀请码不正确',
  GROUP_NOT_FOUND: '目标路由分组不存在或已被删除',
  GROUP_NOT_ALLOWED: '所选路由池未分配给当前团队',
  INVALID_MODEL_ALLOWLIST: '模型白名单配置格式无效',
  INVALID_KEY_NAME: 'API Key 名称长度需在 1–80 个字符之间',
  INVALID_EXPIRES_AT: '过期时间必须晚于当前时间',
  INVALID_IP_ACL: 'IP 黑白名单格式无效',
  IP_ACL_TOO_LARGE: 'IP 黑白名单条目数超出允许上限',
  IP_ACL_CONFLICT: '同一 IP 不能同时出现在白名单与黑名单中',
  INVALID_SCHEDULER_WEIGHT: '调度权重参数无效，请填写合法的有限非负数值',
  INVALID_QUOTA_THRESHOLD: '配额自动暂停阈值必须在 0–100 之间',
  INVALID_CONCURRENCY: '并发上限超出允许范围',
  INVALID_MULTIPLIER: '倍率参数无效，需为非负有限数值',
  DUPLICATE_JSON_KEY: '请求 JSON 包含重复字段',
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
  options: RequestInit & { skipAuth?: boolean; timeoutMs?: number } = {},
): Promise<T> {
  const { skipAuth, timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS, signal: callerSignal, ...fetchOpts } = options;
  const headers = new Headers(fetchOpts.headers);
  if (!headers.has('Content-Type') && fetchOpts.body && !(fetchOpts.body instanceof FormData)) {
    headers.set('Content-Type', 'application/json');
  }
  const reqToken = !skipAuth ? getStoredToken() : null;
  if (reqToken) {
    headers.set('Authorization', `Bearer ${reqToken}`);
  }

  const controller = new AbortController();
  const onCallerAbort = () => controller.abort(callerSignal?.reason);
  if (callerSignal) {
    if (callerSignal.aborted) {
      controller.abort(callerSignal.reason);
    } else {
      callerSignal.addEventListener('abort', onCallerAbort, { once: true });
    }
  }
  const timer =
    timeoutMs > 0
      ? setTimeout(() => controller.abort(new Error('REQUEST_TIMEOUT')), timeoutMs)
      : null;

  let res: Response;
  try {
    res = await fetch(path, { ...fetchOpts, headers, signal: controller.signal });
  } catch (err) {
    if (controller.signal.aborted && !callerSignal?.aborted) {
      throw new ApiError(408, 'REQUEST_TIMEOUT', '请求超时，请检查网络连接后重试');
    }
    throw err;
  } finally {
    if (timer) clearTimeout(timer);
    if (callerSignal) callerSignal.removeEventListener('abort', onCallerAbort);
  }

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
    const message =
      res.status === 400 && code === 'USER_DISABLED'
        ? '目标用户处于已停用状态，无法执行此操作'
        : (ERROR_CODE_ZH[code] ?? rawMessage);
    // Compare request token against current stored token so a stale 401/403 from a previous
    // account cannot kick out a newly signed-in session (F-050, CR-F-01).
    if (
      !skipAuth &&
      reqToken !== null &&
      reqToken === getStoredToken() &&
      isSessionInvalidStatusCode(res.status, code)
    ) {
      setStoredToken(null);
      if (unauthorizedHandler && !unauthorizedPending) {
        unauthorizedPending = true;
        try {
          unauthorizedHandler();
        } finally {
          setTimeout(() => {
            unauthorizedPending = false;
          }, 50);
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
    if (typeof parsed.ts !== 'number' || !Number.isFinite(parsed.ts) || parsed.data === undefined) {
      return undefined;
    }
    const now = Date.now();
    // Guard against client clock rollback (parsed.ts in the future) as well as normal expiration (F-076).
    if (parsed.ts > now + 60_000 || now - parsed.ts > maxAgeMs) return undefined;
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

interface AuthMeSnapshot {
  tokenFp: string;
  profile: UserProfile;
}

export function loadMatchingAuthSnapshot(): { data: UserProfile; ts: number } | undefined {
  const fp = getTokenFingerprint();
  if (!fp) return undefined;
  const snap = loadSnapshotWithMeta<AuthMeSnapshot>(AUTH_SNAPSHOT_KEY, AUTH_SNAPSHOT_MAX_AGE_MS);
  if (!snap || snap.data.tokenFp !== fp) return undefined;
  return { data: snap.data.profile, ts: snap.ts };
}

export function saveMatchingAuthSnapshot(profile: UserProfile): void {
  const fp = getTokenFingerprint();
  if (!fp) return;
  saveSnapshot<AuthMeSnapshot>(AUTH_SNAPSHOT_KEY, { tokenFp: fp, profile });
}
