import type { UserProfile } from '../types';

export class ApiError extends Error {
  status: number;
  code: string;
  details?: unknown;
  retryAfterSec?: number;

  constructor(
    status: number,
    code: string,
    message: string,
    details?: unknown,
    retryAfterSec?: number,
  ) {
    super(message);
    this.status = status;
    this.code = code;
    this.details = details;
    this.retryAfterSec = retryAfterSec;
  }
}

export const TOKEN_STORAGE_KEY = 'apicloud_token_v1';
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

export const PERMISSION_CHANGED_403_CODES = new Set([
  'ADMIN_REQUIRED',
  'TEAM_LEAD_REQUIRED',
  'TEAM_ACCESS_DENIED',
  'TEAM_REQUIRED',
  'TEAM_DISABLED',
]);

function isSessionInvalidStatusCode(status: number, code: string): boolean {
  return (
    (status === 401 && SESSION_INVALID_401_CODES.has(code)) ||
    (status === 403 && (code === 'USER_DISABLED' || code === 'ADMIN_INACTIVE'))
  );
}

export function isSessionInvalidError(err: unknown): boolean {
  return err instanceof ApiError && isSessionInvalidStatusCode(err.status, err.code);
}

let unauthorizedHandler: (() => void) | null = null;
let permissionChangedHandler: (() => void) | null = null;
let unauthorizedPending = false;
let unauthorizedTimer: ReturnType<typeof setTimeout> | null = null;
const DEFAULT_REQUEST_TIMEOUT_MS = 30_000;

export function resetApiClientStateForTest(): void {
  if (unauthorizedTimer !== null) {
    clearTimeout(unauthorizedTimer);
    unauthorizedTimer = null;
  }
  unauthorizedPending = false;
}

export function registerUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

export function registerPermissionChangedHandler(handler: (() => void) | null): void {
  permissionChangedHandler = handler;
}

/**
 * Only retry transient network errors or 5xx responses; NEVER retry any 4xx (including 408/429/400/422) (R2-094).
 */
export function shouldRetryQuery(failureCount: number, error: unknown): boolean {
  if (error instanceof ApiError && error.status >= 400 && error.status < 500) {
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
    return localStorage.getItem(TOKEN_STORAGE_KEY);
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
      localStorage.setItem(TOKEN_STORAGE_KEY, token);
    } else {
      localStorage.removeItem(TOKEN_STORAGE_KEY);
    }
  } catch {
    // ignore storage failures in private browsing
  }
}

export const ERROR_CODE_ZH: Record<string, string> = {
  FORBIDDEN_OUTBOUND_HOST: '主机地址不能指向本机回环、私网、CGNAT 或内网保留地址',
  INVALID_BASE_URL: '上游地址协议或主机不受允许（必须为公网 HTTPS 地址且无控制字符）',
  INVALID_PROXY_NAME: '代理名称长度需在 1–100 个字符之间',
  INVALID_PROXY_HOST: '代理主机地址格式无效',
  INVALID_PROXY_PORT: '代理端口必须在 1–65535 之间',
  INVALID_PROXY_PROTOCOL: '代理协议仅支持 http、https、socks5 或 socks5h',
  INVALID_PROXY_URL: '代理 URL 格式无效',
  INVALID_PROXY_CREDENTIALS: '代理认证凭据格式或长度无效',
  INVALID_FALLBACK_MODE: '代理故障回退模式仅支持 none、proxy 或 direct',
  BACKUP_PROXY_REQUIRED: '故障回退模式为备用代理时必须选择备用代理',
  BACKUP_PROXY_NOT_FOUND: '目标备用代理不存在或已停用',
  BACKUP_PROXY_CYCLE: '备用代理配置存在自引用或循环依赖',
  PROXY_NOT_FOUND: '目标代理不存在、已停用或已被删除',
  PROXY_ALREADY_EXISTS: '同名代理已存在',
  PROXY_DISABLED: '绑定的出口代理当前已停用',
  UPSTREAM_PROXY_INVALID: '上游代理配置无效',
  UPSTREAM_BODY_READ_ERROR: '读取上游响应体失败',
  UPSTREAM_BODY_TOO_LARGE: '上游响应体超出大小上限',
  UPSTREAM_BODY_READ_TIMEOUT: '读取上游响应体超时',
  OUTBOUND_HOST_DNS_TIMEOUT: '主机域名 DNS 解析超时，请检查域名是否可正常解析',
  OUTBOUND_HOST_UNRESOLVABLE: '主机域名无法解析出有效的公网 IP 地址',
  PROXY_IN_USE: '该代理仍绑定有活跃账号，请先解除账号绑定后再删除',
  PROXY_REFERENCED_AS_BACKUP: '该代理正作为其他代理的备用节点引用，请先解除引用',
  PROXY_PROBE_RATE_LIMITED: '代理探测过于频繁，请稍后再试',
  PROXY_CHANGE_CONFIRMATION_REQUIRED: '更换账号绑定代理可能触发上游风控，请勾选确认更换后再提交',
  QUOTA_REFRESH_RATE_LIMITED: '配额刷新过于频繁，请稍后再试',
  QUOTA_PLANNER_RATE_LIMITED: '配额测算请求过于频繁，请稍后再试',
  INVALID_QUOTA_PLANNER_PARAMS: '配额测算或下发参数无效，请检查统计天数、利用率或限额数值',
  RESET_CREDITS_RATE_LIMITED: '重置卡查询或消耗过于频繁，请稍后再试',
  NO_RESET_CREDITS_AVAILABLE: '当前账号暂无可用的速率限制重置卡',
  ACCOUNT_NOT_FOUND: '目标账号不存在或已被删除',
  ACCOUNT_ALREADY_EXISTS: '同名账号已存在',
  ACCOUNT_MANUALLY_DISABLED: '账号处于手动停用状态，请在编辑弹窗中显式启用',
  ACCOUNT_EXPIRED: '账号订阅已过期，请先更新过期时间后再重置状态',
  NOT_OAUTH_ACCOUNT: '仅 OAuth/Codex 账号支持配额快照探测',
  INVALID_ACCOUNT_NAME: '账号名称长度需在 1–100 个字符之间',
  INVALID_AUTH_TYPE: '认证类型无效（仅支持 apikey、oauth、codex_pat、setup_token）',
  INVALID_CREDENTIALS: '凭据格式无效',
  CREDENTIALS_TOO_LARGE: '凭据内容超出允许体积上限',
  INVALID_EXTRA: '扩展配置字段格式无效',
  EXTRA_TOO_LARGE: '扩展配置超出允许体积上限',
  UNKNOWN_EXTRA_KEY: '扩展配置包含不受支持的键名',
  INVALID_FINGERPRINT_MODE: '指纹收敛模式仅支持 off、device、session 或 full',
  INVALID_DEVICE_ID: '自定义设备指纹 ID 格式不合法',
  INVALID_MODEL_MAPPING: '模型映射配置格式无效',
  INVALID_OAUTH_CODE: 'OAuth 授权码无效或为空',
  INVALID_OAUTH_STATE: 'OAuth 授权状态已过期或无效，请重新生成授权链接',
  OAUTH_STATE_OWNER_MISMATCH: '该 OAuth 授权链接由其他管理员会话发起，请重新生成',
  OAUTH_EXCHANGE_FAILED: 'OAuth 令牌换取失败，请检查授权码并重试',
  OAUTH_EXCHANGE_TIMEOUT: 'OAuth 令牌换取超时，请检查出口代理或网络后重试',
  OAUTH_EXCHANGE_TRANSPORT_ERROR: 'OAuth 令牌换取网络连接失败，请检查代理配置',
  OAUTH_ID_TOKEN_EXPIRED: 'OAuth ID 令牌已过期，请重新发起授权',
  OAUTH_REFRESH_REJECTED: 'OAuth 刷新令牌已被上游拒绝，请重新授权接入',
  OAUTH_REFRESH_TRANSIENT: 'OAuth 令牌刷新遇到临时故障，稍后将自动重试',
  INVALID_OAUTH_ENDPOINT: 'OAuth 端点地址格式无效',
  FORBIDDEN_OAUTH_ENDPOINT: 'OAuth 端点地址不受允许',
  WHAM_USAGE_TIMEOUT: '查询上游配额快照超时，请稍后重试',
  WHAM_USAGE_TRANSPORT_ERROR: '查询上游配额快照网络连接失败',
  WHAM_USAGE_HTTP_ERROR: '上游配额快照接口返回异常状态',
  WHAM_USAGE_UNAUTHORIZED: '上游配额快照鉴权失败，请检查或重新授权该 OpenAI 账号',
  WHAM_RESET_CREDITS_TIMEOUT: '查询上游重置卡次数超时，请稍后重试',
  WHAM_RESET_CREDITS_TRANSPORT_ERROR: '查询上游重置卡次数网络连接失败',
  WHAM_RESET_CREDITS_HTTP_ERROR: '上游重置卡次数接口返回异常状态',
  WHAM_RESET_CREDITS_UNAUTHORIZED: '上游重置卡查询鉴权失败，请检查或重新授权该 OpenAI 账号',
  WHAM_RESET_CONSUME_TIMEOUT: '消耗上游重置卡超时，请稍后查询确认状态',
  WHAM_RESET_CONSUME_TRANSPORT_ERROR: '消耗上游重置卡网络连接失败',
  WHAM_RESET_CONSUME_HTTP_ERROR: '上游重置卡消耗接口返回异常状态',
  WHAM_RESET_CONSUME_UNAUTHORIZED: '上游重置卡消耗鉴权失败，请检查或重新授权该 OpenAI 账号',
  SUBSCRIPTIONS_TIMEOUT: '查询上游订阅信息超时，请稍后重试',
  SUBSCRIPTIONS_TRANSPORT_ERROR: '查询上游订阅信息网络连接失败',
  INVALID_EMAIL: '邮箱格式无效（仅允许标准 ASCII 邮箱地址）',
  INVALID_DOMAIN: '邮箱域名格式无效',
  TOO_MANY_DOMAINS: '邮箱白名单域名数量超出上限',
  INVALID_PURPOSE: '验证码用途参数无效',
  INVALID_REQUEST: '请求内容格式无效',
  USER_DISABLED: '当前账号已被管理员停用，无法操作',
  USER_INACTIVE: '当前账号尚未激活或尚未通过团队审批，暂无法执行此操作',
  USER_NOT_ACTIVE: '该用户尚未激活或已被停用，无法启用其 API Key',
  INVALID_ADMIN_STATUS: '不能将超级管理员设为待入队状态',
  NO_ACTIVE_TEAM: '普通成员激活前必须先分配活跃团队',
  ADMIN_REQUIRED: '需要超级管理员权限',
  TEAM_LEAD_REQUIRED: '需要团队 TL 或超级管理员权限',
  TEAM_ACCESS_DENIED: '无权访问目标团队的数据',
  PUBLIC_STATUS_DISABLED: '管理员已关闭公共状态监控页',
  REGISTRATION_DISABLED: '管理员已关闭自助注册',
  REGISTRATION_DOMAIN_NOT_CONFIGURED: '管理员尚未配置允许注册的企业邮箱域名白名单',
  EMAIL_DOMAIN_NOT_ALLOWED: '该邮箱域名不在允许注册的白名单范围内',
  EMAIL_ALREADY_REGISTERED: '该邮箱已注册过账号，请直接登录',
  OTP_REQUIRED: '请先获取 6 位邮箱验证码',
  OTP_INVALID: '邮箱验证码不正确，请重新核对',
  OTP_EXPIRED: '邮箱验证码已过期或已使用，请重新获取',
  OTP_USED: '该验证码已被使用，请重新获取',
  OTP_MAX_ATTEMPTS: '验证码错误次数过多，请重新获取',
  OTP_COOLDOWN: '验证码发送过于频繁，请 60 秒后再试',
  OTP_DAILY_LIMIT: '该邮箱今日验证码发送次数已达上限，请明日再试',
  LOGIN_RATE_LIMITED: '登录尝试过于频繁，请稍后再试',
  REGISTER_RATE_LIMITED: '注册尝试过于频繁，请稍后再试',
  PASSWORD_CHANGE_RATE_LIMITED: '修改密码过于频繁，请稍后再试',
  OTP_RATE_LIMITED: '验证码发送过于频繁，请稍后再试',
  KEY_CREATE_RATE_LIMITED: '创建 API Key 过于频繁，请稍后再试',
  KEY_LOOKUP_RATE_LIMITED: 'API Key 查询过于频繁，请稍后再试',
  KEY_LIMIT_REACHED: '当前账号可创建的活跃 API Key 数量已达上限',
  KEY_NOT_FOUND: '目标 API Key 不存在或已被删除',
  INVALID_API_KEY: 'API Key 无效或不存在',
  API_KEY_INACTIVE: 'API Key 当前处于停用状态',
  API_KEY_EXPIRED: 'API Key 已超过有效期',
  TEAM_JOIN_RATE_LIMITED: '加入团队或邀请码校验过于频繁，请稍后再试',
  TEAM_SWITCH_RATE_LIMITED: '切换团队或邀请码校验过于频繁，请稍后再试',
  TEAM_REQUIRED: '请先加入已激活的团队后再创建 API Key',
  TEAM_CHANGED_CONCURRENTLY: '您的团队归属刚刚发生变更，请刷新页面后重试',
  TEAM_NOT_FOUND: '目标团队不存在或已被删除',
  TEAM_ALREADY_EXISTS: '同名或同标识的团队已存在',
  TEAM_DISABLED: '目标团队已停用，无法访问、加入或分配成员',
  TEAM_INACTIVE: '所属团队当前处于未激活或停用状态',
  INVALID_TEAM_NAME: '团队名称长度需在 1–100 个字符之间',
  INVALID_SLUG: '团队标识仅支持小写字母、数字和连字符',
  INVALID_TEAM_ROLE: '团队角色仅支持 member 或 tl',
  INVALID_JOIN_POLICY: '加入策略仅支持 open、approval、join_code 或 closed',
  JOIN_CODE_REQUIRED: '邀请码加入策略必须设置 4–64 位邀请码',
  ALREADY_IN_TEAM: '您已加入团队，无需重复提交',
  SAME_TEAM: '您当前已在该团队中',
  TEAM_CLOSED: '目标团队已关闭自助加入',
  INVALID_JOIN_CODE: '团队邀请码不正确或长度不合规（需 4–64 位）',
  MEMBER_NOT_FOUND: '未找到符合条件的团队成员记录',
  GROUP_NOT_FOUND: '目标路由分组不存在、已停用或已被删除',
  GROUP_DISABLED: '目标路由分组已停用',
  GROUP_REQUIRED: '所在团队尚未分配可用路由池，请联系管理员配置',
  NO_ACTIVE_GROUP: '系统当前没有可用的活跃路由分组',
  GROUP_ALREADY_EXISTS: '同名路由分组已存在',
  GROUP_NOT_ACTIVE: '该路由分组已停用或删除，无法启用绑定其上的 API Key',
  GROUP_NOT_ALLOWED: '所选路由池未分配给当前团队',
  GROUP_NOT_PERMITTED: '该 API Key 所属路由池不在当前团队允许范围内',
  GROUP_NOT_PERMITTED_FOR_TEAM: '该 Key 所属路由池不在用户当前团队允许范围内',
  INVALID_GROUP_NAME: '分组名称长度需在 1–100 个字符之间',
  INVALID_MODEL_ALLOWLIST: '模型白名单配置格式无效',
  INVALID_KEY_NAME: 'API Key 名称长度需在 1–80 个字符之间',
  INVALID_EXPIRES_AT: '过期时间必须晚于当前时间',
  INVALID_IP_ACL: 'IP 黑白名单格式无效',
  IP_ACL_TOO_LARGE: 'IP 黑白名单条目数超出允许上限',
  IP_ACL_CONFLICT: '同一 IP 不能同时出现在白名单与黑名单中',
  CORRUPTED_IP_ACL: 'IP 黑白名单配置损坏，请重新保存',
  IP_BLOCKED: '当前客户端 IP 位于 API Key 黑名单中，已拒绝访问',
  IP_NOT_ALLOWED: '当前客户端 IP 不在 API Key 白名单允许范围内',
  INVALID_SCHEDULER_WEIGHT: '调度权重参数无效，请填写合法的有限非负数值',
  INVALID_SCHEDULER_TOP_K: 'Top-K 候选数量必须在 1–8 之间',
  INVALID_STICKY_TTFT: '粘性逃逸 TTFT 阈值参数无效',
  INVALID_STICKY_ERROR_RATE: '粘性逃逸错误率阈值参数无效',
  INVALID_CODEX_POLICY: 'Codex 客户端策略配置无效',
  INVALID_QUOTA_THRESHOLD: '配额自动暂停阈值必须在 0–100 之间',
  INVALID_QUOTA_LIMIT: '配额上限不能为负数',
  QUOTA_LIMIT_TOO_LARGE: '配额上限不能超过 $10,000,000',
  AMOUNT_OVERFLOW: '金额数值超出系统定点精度上限',
  INVALID_RPM_LIMIT: 'RPM 上限必须在 1–100,000 之间',
  INVALID_MULTIPLIER: '倍率参数必须在 0.0001–1000 之间',
  INVALID_ID_LIST: 'ID 列表格式无效或包含非法条目',
  INVALID_STATUS: '状态值无效',
  INVALID_RANGE: '时间范围参数无效',
  INVALID_INPUT: '请求包含非法字符（如空字节）',
  INVALID_JSON: '请求 JSON 格式无效或字段类型不匹配',
  INVALID_QUERY_PARAMS: '查询参数格式无效',
  INVALID_PATH_PARAMS: '路径参数格式无效',
  INVALID_SETTINGS_PAYLOAD: '系统配置项格式无效',
  INVALID_CURATED_MODELS: '监控模型列表格式无效或超过 64 个上限',
  INVALID_SITE_NAME: '站点名称长度需在 1–64 个字符之间',
  INVALID_LOG_LEVEL: '日志级别仅支持 trace、debug、info、warn 或 error',
  TOO_MANY_ITEMS: '提交的关联条目数量超出单次上限',
  DUPLICATE_JSON_KEY: '请求 JSON 包含重复字段',
  INVALID_USERNAME: '展示名称长度需在 1–64 个字符之间',
  INVALID_NOTES: '备注长度不能超过 1000 个字符',
  INVALID_DESCRIPTION: '描述长度不能超过 500 个字符',
  INVALID_ROLE: '无效的系统角色',
  CANNOT_DEMOTE_SELF: '不能取消自己的超级管理员权限',
  CANNOT_DISABLE_SELF: '不能停用自己的超级管理员账号',
  CANNOT_DELETE_SELF: '不能删除当前登录的管理员账号',
  USER_NOT_FOUND: '目标用户不存在或已被删除',
  LAST_ADMIN_REQUIRED: '系统必须至少保留一位活跃的超级管理员',
  WEAK_PASSWORD: '新密码长度需在 8–128 个字符之间',
  WRONG_PASSWORD: '当前密码不正确',
  PASSWORD_CHANGED_CONCURRENTLY: '密码已在其他会话中被修改，请重试',
  SMTP_NOT_CONFIGURED: '系统暂未配置发信服务，请联系管理员',
  SMTP_TIMEOUT: '邮件服务器连接超时，请稍后重试',
  INVALID_RESPONSE_FORMAT: '服务端返回了非预期的响应格式，请稍后重试',
  ADMIN_INACTIVE: '当前管理员账号未处于活跃状态，已终止会话',
  AUTH_REQUIRED: '请先登录后再访问此功能',
  INVALID_AUTH_SCHEME: '认证请求头格式无效，请重新登录',
  INVALID_TOKEN: '登录会话已过期或无效，请重新登录',
  DATABASE_ERROR: '数据库服务暂时异常，请稍后重试',
  REDIS_ERROR: '缓存服务暂时异常，请稍后重试',
  INTERNAL_ERROR: '服务端内部错误，请稍后重试',
  NOT_FOUND: '请求的资源不存在或已被删除',
  INVALID_CONTENT_TYPE: '请求内容类型不受支持（需为 application/json）',
  PAYLOAD_TOO_LARGE: '请求体体积超出服务端允许上限',
};

function sanitizeNonJsonErrorText(raw: string, status: number, statusText: string): string {
  let plain = raw;
  if (raw.includes('<')) {
    if (typeof DOMParser === 'undefined') {
      return statusText || `HTTP ${status}`;
    }
    const doc = new DOMParser().parseFromString(raw, 'text/html');
    for (const el of doc.querySelectorAll('script, style, noscript')) {
      el.remove();
    }
    plain = doc.body?.textContent ?? '';
  }
  const stripped = plain.replace(/\s+/g, ' ').trim();
  if (!stripped) return statusText || `HTTP ${status}`;
  return stripped.length > 200 ? `${stripped.slice(0, 200)}…` : stripped;
}

function parseRetryAfterSeconds(headers: Headers): number | undefined {
  const raw = headers.get('retry-after');
  if (!raw) return undefined;
  const trimmed = raw.trim();
  if (/^\d+$/.test(trimmed)) {
    const secs = Number(trimmed);
    return Number.isFinite(secs) && secs >= 0 ? secs : undefined;
  }
  const dateMs = Date.parse(trimmed);
  if (!Number.isNaN(dateMs)) {
    return Math.max(0, Math.ceil((dateMs - Date.now()) / 1000));
  }
  return undefined;
}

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

  // Keep timeout active through BOTH fetch headers AND response body stream reading (R2-094)
  let res: Response;
  let payload: unknown;
  let isJson = false;
  let jsonParseFailed = false;
  try {
    res = await fetch(path, { ...fetchOpts, headers, signal: controller.signal });
    const contentType = (res.headers.get('content-type') || '').toLowerCase();
    isJson = contentType.includes('application/json');
    if (isJson) {
      const text = await res.text();
      if (!text.trim()) {
        payload = null;
      } else {
        try {
          payload = JSON.parse(text);
        } catch {
          jsonParseFailed = true;
          payload = text;
        }
      }
    } else {
      payload = await res.text().catch(() => '');
    }
  } catch (err) {
    if (controller.signal.aborted && !callerSignal?.aborted) {
      throw new ApiError(408, 'REQUEST_TIMEOUT', '请求超时，请检查网络连接后重试');
    }
    throw err;
  } finally {
    if (timer) clearTimeout(timer);
    if (callerSignal) callerSignal.removeEventListener('abort', onCallerAbort);
  }

  if (!res.ok) {
    const retryAfterSec = parseRetryAfterSeconds(res.headers);
    const errObj =
      payload && typeof payload === 'object'
        ? (payload as Record<string, unknown>).error ?? payload
        : null;
    const rec = errObj && typeof errObj === 'object' ? (errObj as Record<string, unknown>) : {};
    const code = String(rec.code || `HTTP_${res.status}`);
    const rawMessage =
      typeof rec.message === 'string' && rec.message.trim()
        ? rec.message
        : typeof payload === 'string'
          ? sanitizeNonJsonErrorText(payload, res.status, res.statusText)
          : res.statusText || `HTTP ${res.status}`;
    let message =
      (res.status === 400 || res.status === 409) && code === 'USER_DISABLED'
        ? '目标用户处于已停用状态，无法执行此操作'
        : res.status === 401 && code === 'INVALID_CREDENTIALS'
          ? '邮箱或密码不正确'
          : (ERROR_CODE_ZH[code] ?? rawMessage);
    if (res.status === 429 && retryAfterSec !== undefined && retryAfterSec > 0) {
      message = `${message}（约 ${retryAfterSec} 秒后可重试）`;
    }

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
          if (unauthorizedTimer !== null) clearTimeout(unauthorizedTimer);
          unauthorizedTimer = setTimeout(() => {
            unauthorizedTimer = null;
            unauthorizedPending = false;
          }, 50);
        }
      }
    } else if (
      !skipAuth &&
      reqToken !== null &&
      reqToken === getStoredToken() &&
      res.status === 403 &&
      PERMISSION_CHANGED_403_CODES.has(code)
    ) {
      // Trigger immediate auth-me revalidation when role/team permissions change (R2-156)
      permissionChangedHandler?.();
    }
    throw new ApiError(res.status, code, message, payload, retryAfterSec);
  }

  // Reject unexpected HTML or truncated JSON on 200 OK instead of returning null/string (R2-094)
  if (res.status !== 204 && (!isJson || jsonParseFailed || payload === null)) {
    throw new ApiError(
      502,
      'INVALID_RESPONSE_FORMAT',
      ERROR_CODE_ZH.INVALID_RESPONSE_FORMAT,
      payload,
    );
  }

  return payload as T;
}

export function saveSnapshot<T>(key: string, data: T): number {
  const ts = Date.now();
  try {
    localStorage.setItem(
      `${SNAP_PREFIX}${key}`,
      JSON.stringify({ ts, data }),
    );
  } catch {
    // ignore quota errors
  }
  return ts;
}

export function removeSnapshot(key: string): void {
  try {
    localStorage.removeItem(`${SNAP_PREFIX}${key}`);
  } catch {
    // ignore storage failures
  }
}

export function loadSnapshotWithMeta<T>(
  key: string,
  maxAgeMs = 120_000,
  validator?: (data: unknown) => data is T,
): { data: T; ts: number } | undefined {
  const storageKey = `${SNAP_PREFIX}${key}`;
  try {
    const raw = localStorage.getItem(storageKey);
    if (!raw) return undefined;
    const parsed = JSON.parse(raw) as { ts?: unknown; data?: unknown };
    if (
      !parsed ||
      typeof parsed !== 'object' ||
      typeof parsed.ts !== 'number' ||
      !Number.isFinite(parsed.ts) ||
      parsed.data === undefined ||
      parsed.data === null
    ) {
      localStorage.removeItem(storageKey);
      return undefined;
    }
    const now = Date.now();
    if (parsed.ts > now + 60_000 || now - parsed.ts > maxAgeMs) {
      localStorage.removeItem(storageKey);
      return undefined;
    }
    if (validator && !validator(parsed.data)) {
      localStorage.removeItem(storageKey);
      return undefined;
    }
    return { data: parsed.data as T, ts: parsed.ts };
  } catch {
    try {
      localStorage.removeItem(storageKey);
    } catch {
      // ignore
    }
    return undefined;
  }
}

export function loadSnapshot<T>(
  key: string,
  maxAgeMs = 120_000,
  validator?: (data: unknown) => data is T,
): T | undefined {
  return loadSnapshotWithMeta<T>(key, maxAgeMs, validator)?.data;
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

function isValidAuthMeSnapshot(val: unknown): val is AuthMeSnapshot {
  if (!val || typeof val !== 'object') return false;
  const rec = val as Record<string, unknown>;
  if (typeof rec.tokenFp !== 'string' || !rec.profile || typeof rec.profile !== 'object') {
    return false;
  }
  const prof = rec.profile as Record<string, unknown>;
  return (
    typeof prof.id === 'number' &&
    typeof prof.email === 'string' &&
    typeof prof.role === 'string' &&
    typeof prof.status === 'string' &&
    Boolean(prof.quota && typeof prof.quota === 'object')
  );
}

export function loadMatchingAuthSnapshot(): { data: UserProfile; ts: number } | undefined {
  try {
    const fp = getTokenFingerprint();
    if (!fp) return undefined;
    const snap = loadSnapshotWithMeta<AuthMeSnapshot>(
      AUTH_SNAPSHOT_KEY,
      AUTH_SNAPSHOT_MAX_AGE_MS,
      isValidAuthMeSnapshot,
    );
    if (!snap || snap.data.tokenFp !== fp) return undefined;
    return { data: snap.data.profile, ts: snap.ts };
  } catch {
    removeSnapshot(AUTH_SNAPSHOT_KEY);
    return undefined;
  }
}

export function saveMatchingAuthSnapshot(
  profile: UserProfile,
  expectedToken?: string | null,
): void {
  const currentToken = getStoredToken();
  if (expectedToken !== undefined && expectedToken !== currentToken) return;
  const fp = getTokenFingerprint(currentToken);
  if (!fp) return;
  saveSnapshot<AuthMeSnapshot>(AUTH_SNAPSHOT_KEY, { tokenFp: fp, profile });
}
