import type { ErrorLogItem } from '../types';
import { formatDurationMs, formatExactTime } from './format';

export type DiagnosticAudience = 'member' | 'team' | 'admin';
export type DiagnosticTone = 'red' | 'amber' | 'neutral';

export interface ErrorCategoryMeta {
  code: string;
  label: string;
  tone: DiagnosticTone;
  userHint: string;
  adminHint: string;
}

export interface ErrorPhaseMeta {
  code: string;
  label: string;
  description: string;
}

export interface SlaBadgeMeta {
  label: string;
  shortLabel: string;
  tone: DiagnosticTone;
  description: string;
}

const ERROR_CATEGORY_META: Record<string, ErrorCategoryMeta> = {
  // 18 canonical ErrorCategory values
  content_policy: {
    code: 'content_policy',
    label: '内容安全拦截',
    tone: 'amber',
    userHint: '请求内容触发了上游安全策略，请调整提示词或输入内容后重试。',
    adminHint: '上游返回内容合规拦截（非账号/代理故障），不触发账号冷却，建议调用方调整输入。',
  },
  authentication: {
    code: 'authentication',
    label: '鉴权失败',
    tone: 'red',
    userHint: 'API Key 无效、已停用/过期，或请求头缺少合法的 Authorization / x-api-key 凭据。',
    adminHint: '客户端 API Key 鉴权未通过，或上游 OAuth Token 失效（若阶段为 upstream，请检查对应账号 OAuth 续期状态）。',
  },
  context_limit: {
    code: 'context_limit',
    label: '上下文超限',
    tone: 'amber',
    userHint: '当前对话或输入 Token 长度超过模型上下文窗口上限，请精简上下文或执行 /compact 压缩后重试。',
    adminHint: '请求输入超出模型最大上下文长度，属调用侧参数问题，非号池故障。',
  },
  invalid_request: {
    code: 'invalid_request',
    label: '请求参数无效',
    tone: 'amber',
    userHint: '请求体格式、字段值、工具定义或客户端标识不符合接口规范，请核对客户端版本与参数。',
    adminHint: '客户端传入非法参数、缺少必填字段或触发流内 4xx 业务错误，结合 User-Agent 与错误信息定位调用方配置。',
  },
  model_unsupported: {
    code: 'model_unsupported',
    label: '模型不支持',
    tone: 'amber',
    userHint: '目标模型不在当前分组允许列表内或当前通道不支持，请核对模型名称与分组白名单。',
    adminHint: '检查对应路由分组的模型白名单设置，或确认所选 OpenAI 账号套餐是否支持该模型。',
  },
  group_access: {
    code: 'group_access',
    label: '权限或客户端受限',
    tone: 'red',
    userHint: '当前 API Key 无权访问目标分组，或使用了网关未放行的客户端（仅允许 Codex 官方客户端 / OpenAI SDK）。',
    adminHint: '核对用户团队/分组路由归属、Client Gate 策略（enforce_allowed_clients / enforce_codex_cli_only）及请求 User-Agent。',
  },
  quota_or_balance: {
    code: 'quota_or_balance',
    label: '额度已达上限',
    tone: 'amber',
    userHint: '个人或 API Key 的 5h / 1d / 7d / 总额度已耗尽，请前往「个人概览」或「我的 API Key」查看水位并等待重置。',
    adminHint: '用户或密钥触发平台配额上限（429 insufficient_quota），按需在「用户与额度」或「全局 API Key」中调整配额。',
  },
  account_pool_unavailable: {
    code: 'account_pool_unavailable',
    label: '号池暂无可用账号',
    tone: 'red',
    userHint: '当前路由通道暂无可调度资源（可能全部处于配额暂停、冷却或维护中），请稍后重试或联系管理员。',
    adminHint: '目标分组内无符合条件的活跃账号：检查「OpenAI 账号池」是否存在配额暂停、限流冷却、异常状态或仅 Codex 限制。',
  },
  rate_or_capacity: {
    code: 'rate_or_capacity',
    label: '速率或并发限流',
    tone: 'amber',
    userHint: '触发了个人/密钥并发、RPM 限流或上游短暂限速，请降低并发频率并稍后重试。',
    adminHint: '若阶段为 client 则为本地并发/RPM 限流；若为 upstream 则为上游 429/529 限速，检查账号冷却与池内并发水位。',
  },
  capacity_shed: {
    code: 'capacity_shed',
    label: '上游并发降载',
    tone: 'amber',
    userHint: '上游服务瞬时繁忙主动降载，网关已尝试避让；请稍等数秒后重试。',
    adminHint: '上游触发瞬时容量降载（CapacityShed），系统已按隔离策略不写账号冷却、不惩罚 EWMA；如高频出现请检查上游高峰负载。',
  },
  timeout: {
    code: 'timeout',
    label: '响应超时',
    tone: 'amber',
    userHint: '等待上游首字输出或流式响应超时，高推理模型偶发耗时较长，建议重试或降低单轮复杂度。',
    adminHint: '排查出口代理延迟与丢包、高思考首字超时配置（first_output_timeout）及账号 10 分钟流超时滑窗。',
  },
  transport_or_stream: {
    code: 'transport_or_stream',
    label: '网络或流传输中断',
    tone: 'red',
    userHint: '网关与上游之间的连接意外中断或返回空流，请直接重试；若持续出现请联系管理员。',
    adminHint: '检查出口代理连通性、TLS/HTTP2 协议错误及代理 H2→H1 降级状态；结合 CF-Ray 与内部诊断详情定位断连节点。',
  },
  upstream_forbidden: {
    code: 'upstream_forbidden',
    label: '上游风控拒绝 (403)',
    tone: 'red',
    userHint: '上游服务暂时拒绝了本次通道请求，请稍后重试；若反复出现请联系管理员检查通道。',
    adminHint: '重点排查出口代理 IP 质量/风控、账号 3 小时 403 滑窗及账号停用状态，必要时更换干净住宅/原生出口代理。',
  },
  not_found: {
    code: 'not_found',
    label: '资源或会话不存在',
    tone: 'amber',
    userHint: '请求的响应 ID、端点路径或会话状态不存在或已过期，请开启新会话或检查请求路径。',
    adminHint: '客户端请求了不存在的端点或过期的 previous_response_id，检查请求路径与客户端会话粘性配置。',
  },
  client_cancelled: {
    code: 'client_cancelled',
    label: '客户端主动中断',
    tone: 'neutral',
    userHint: '客户端在完整响应接收前主动关闭了连接（如手动取消或本地超时），不计入服务异常。',
    adminHint: '调用方在流式响应结束前断开连接（499，非 SLA，不惩罚账号 EWMA）；若特定用户高频出现，请提醒其检查本地网络或客户端超时。',
  },
  upstream_5xx: {
    code: 'upstream_5xx',
    label: '上游服务端异常',
    tone: 'red',
    userHint: '上游模型服务返回 5xx 临时故障，请稍后重试。',
    adminHint: '上游返回 500/502/503 等服务端错误，核对上游状态码与 CF-Ray，确认是否全网波动或单账号异常。',
  },
  internal: {
    code: 'internal',
    label: '网关内部异常',
    tone: 'red',
    userHint: '网关内部处理出现异常或缓存服务短暂不可达，请稍后重试并附带 Request ID 反馈管理员。',
    adminHint: '检查网关服务日志、PostgreSQL/Redis 健康状态与内存预算告警，使用 Request ID 关联检索后端日志。',
  },
  other: {
    code: 'other',
    label: '其他异常',
    tone: 'neutral',
    userHint: '请求未能正常完成，请附带 Request ID 联系管理员进一步排查。',
    adminHint: '结合状态码、阶段、Request ID 与内部诊断信息在后端日志中进一步定位根因。',
  },

  // 9 user_safe_category fallback buckets (when legacy rows only expose `category`)
  auth: {
    code: 'auth',
    label: '鉴权或权限异常',
    tone: 'red',
    userHint: '请确认 API Key 有效、未被停用、归属正确分组，且客户端在允许列表中。',
    adminHint: '核对客户端鉴权凭据、团队/分组访问策略及上游 401/403 状态。',
  },
  service_unavailable: {
    code: 'service_unavailable',
    label: '通道暂不可用',
    tone: 'red',
    userHint: '当前通道暂无可用上游账号或服务正在恢复，请稍后重试；若持续不可用请联系管理员。',
    adminHint: '路由阶段未选中可用账号或服务过载，检查对应分组账号池实时状态与冷却窗口。',
  },
  upstream: {
    code: 'upstream',
    label: '上游通道异常',
    tone: 'red',
    userHint: '上游服务出现临时波动、超时或连接中断，建议稍后重试。',
    adminHint: '检查上游状态码、出口代理延迟与账号健康指标。',
  },
  rate_limit: {
    code: 'rate_limit',
    label: '请求限流',
    tone: 'amber',
    userHint: '触发并发/RPM 限流或上游繁忙，请稍候降低并发后重试。',
    adminHint: '区分本地 RPM/并发限流与上游 429 限速，按需调整并发上限或扩容号池。',
  },
  quota: {
    code: 'quota',
    label: '额度不足',
    tone: 'amber',
    userHint: '当前个人或密钥额度已达上限，请在个人概览中确认各周期配额剩余情况。',
    adminHint: '用户或 API Key 触发周期/总额度限制。',
  },
};

const ERROR_PHASE_META: Record<string, ErrorPhaseMeta> = {
  client: {
    code: 'client',
    label: '客户端阶段',
    description: '在请求鉴权、客户端校验、配额/并发准入或流式接收期间由调用方侧触发',
  },
  routing: {
    code: 'routing',
    label: '路由调度阶段',
    description: '在为请求选择可用 OpenAI 账号或路由池时触发',
  },
  upstream: {
    code: 'upstream',
    label: '上游执行阶段',
    description: '在与上游 OpenAI 服务或出口代理交互过程中触发',
  },
  internal: {
    code: 'internal',
    label: '网关内部阶段',
    description: '在网关自身组件（数据库、Redis 或内部处理流程）中触发',
  },
};

export const DIAGNOSTIC_STATUS_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: '400', label: '400 请求参数无效' },
  { value: '401', label: '401 鉴权失败' },
  { value: '403', label: '403 权限/风控拒绝' },
  { value: '404', label: '404 资源不存在' },
  { value: '429', label: '429 配额或限流' },
  { value: '499', label: '499 客户端中断' },
  { value: '500', label: '500 内部错误' },
  { value: '502', label: '502 上游网关异常' },
  { value: '503', label: '503 过载或无可用号' },
  { value: '504', label: '504 上游超时' },
];

export const DIAGNOSTIC_CATEGORY_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: 'account_pool_unavailable', label: '号池暂无可用账号' },
  { value: 'capacity_shed', label: '上游并发降载' },
  { value: 'rate_or_capacity', label: '速率或并发限流' },
  { value: 'quota_or_balance', label: '额度已达上限' },
  { value: 'timeout', label: '响应超时' },
  { value: 'transport_or_stream', label: '网络或流传输中断' },
  { value: 'upstream_5xx', label: '上游服务端异常' },
  { value: 'upstream_forbidden', label: '上游风控拒绝 (403)' },
  { value: 'client_cancelled', label: '客户端主动中断' },
  { value: 'authentication', label: '鉴权失败' },
  { value: 'group_access', label: '权限或客户端受限' },
  { value: 'invalid_request', label: '请求参数无效' },
  { value: 'context_limit', label: '上下文超限' },
  { value: 'model_unsupported', label: '模型不支持' },
  { value: 'content_policy', label: '内容安全拦截' },
  { value: 'not_found', label: '资源或会话不存在' },
  { value: 'internal', label: '网关内部异常' },
  { value: 'other', label: '其他异常' },
];

export function hasActiveTextSelection(): boolean {
  if (typeof window === 'undefined') return false;
  return Boolean(window.getSelection?.()?.toString().trim());
}

export function resolveErrorCategoryCode(
  item: Pick<ErrorLogItem, 'error_category' | 'category' | 'status_code'>,
): string {
  const fine = (item.error_category ?? '').trim();
  if (fine) return fine;
  const bucket = (item.category ?? '').trim();
  if (bucket) return bucket;
  if (item.status_code === 499) return 'client_cancelled';
  if (item.status_code === 504) return 'timeout';
  if (item.status_code === 429) return 'rate_limit';
  if (item.status_code === 401) return 'authentication';
  if (item.status_code === 403) return 'group_access';
  return 'other';
}

export function getErrorCategoryMeta(
  categoryCode: string | null | undefined,
  statusCode?: number | null,
): ErrorCategoryMeta {
  const key = (categoryCode ?? '').trim().toLowerCase();
  if (key && ERROR_CATEGORY_META[key]) {
    return ERROR_CATEGORY_META[key];
  }
  if (statusCode === 499) return ERROR_CATEGORY_META.client_cancelled;
  if (statusCode === 504) return ERROR_CATEGORY_META.timeout;
  if (statusCode === 429) return ERROR_CATEGORY_META.rate_limit;
  if (statusCode === 503) return ERROR_CATEGORY_META.service_unavailable;
  if (statusCode === 502) return ERROR_CATEGORY_META.upstream_5xx;
  if (statusCode === 401) return ERROR_CATEGORY_META.authentication;
  if (statusCode === 403) return ERROR_CATEGORY_META.group_access;
  return {
    ...ERROR_CATEGORY_META.other,
    code: key || 'other',
  };
}

export function getErrorPhaseMeta(phase: string | null | undefined): ErrorPhaseMeta {
  const key = (phase ?? '').trim().toLowerCase();
  if (key && ERROR_PHASE_META[key]) {
    return ERROR_PHASE_META[key];
  }
  return {
    code: key || 'unknown',
    label: key || '未知阶段',
    description: '未标记具体执行阶段',
  };
}

/**
 * Accurately classify SLA status so 499 client disconnects and local 429 rate-limit rows
 * are never mislabeled as upstream failover hops ("自动重试跳（非 SLA）").
 */
export function classifySlaBadge(
  item: Pick<ErrorLogItem, 'count_in_sla' | 'status_code' | 'error_category' | 'error_phase'>,
): SlaBadgeMeta {
  if (item.count_in_sla !== false) {
    return {
      label: '终端失败（计入 SLA）',
      shortLabel: '终端失败',
      tone: 'red',
      description: '请求最终失败并返回给调用方，已计入通道可用率与 SLA 统计。',
    };
  }
  const cat = (item.error_category ?? '').trim().toLowerCase();
  const phase = (item.error_phase ?? '').trim().toLowerCase();
  if (item.status_code === 499 || cat === 'client_cancelled') {
    return {
      label: '客户端中断（非 SLA）',
      shortLabel: '客户端中断（非 SLA）',
      tone: 'neutral',
      description: '客户端在流式响应结束前主动断开连接，不计入通道 SLA，也不惩罚上游账号评分。',
    };
  }
  if (phase === 'client' && item.status_code === 429) {
    return {
      label: '本地限流（非 SLA）',
      shortLabel: '本地限流（非 SLA）',
      tone: 'amber',
      description: '请求在网关准入层触发本地并发或 RPM 限流（10 秒防抖采样），不计入上游 SLA。',
    };
  }
  if (phase === 'client') {
    return {
      label: '客户端异常（非 SLA）',
      shortLabel: '客户端异常（非 SLA）',
      tone: 'neutral',
      description: '调用方参数或流内 4xx 业务异常，不计入上游通道 SLA。',
    };
  }
  return {
    label: '自动重试跳（非 SLA）',
    shortLabel: '自动重试跳（非 SLA）',
    tone: 'amber',
    description: '单次上游尝试失败后由网关自动切换其他账号重试，未直接计入最终 SLA 失败数。',
  };
}

export function diagnosticToneBadgeClass(tone: DiagnosticTone): string {
  if (tone === 'amber') {
    return 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]';
  }
  if (tone === 'neutral') {
    return 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]';
  }
  return 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]';
}

export function summarizeUserAgent(ua: string | null | undefined): string {
  const raw = (ua ?? '').trim();
  if (!raw) return '—';
  const codexMatch = raw.match(/codex[_-]?cli[_-]?rs\/([^\s;()]+)/i);
  if (codexMatch) return `Codex CLI ${codexMatch[1]}`;
  const codexAppMatch = raw.match(/codex[\s_-]+app[\s_-]+server\/([^\s;()]+)/i);
  if (codexAppMatch) return `Codex App ${codexAppMatch[1]}`;
  const pyMatch = raw.match(/OpenAI\/Python\s+([^\s;()]+)/i);
  if (pyMatch) return `OpenAI Python ${pyMatch[1]}`;
  const jsMatch = raw.match(/OpenAI\/JS\s+([^\s;()]+)/i);
  if (jsMatch) return `OpenAI JS ${jsMatch[1]}`;
  if (raw.length > 36) return `${raw.slice(0, 36)}…`;
  return raw;
}

export function buildDiagnosticReport(
  item: ErrorLogItem,
  audience: DiagnosticAudience,
  resolved?: {
    accountLabel?: string;
    proxyLabel?: string;
    apiKeyLabel?: string;
  },
): string {
  const catCode = resolveErrorCategoryCode(item);
  const catMeta = getErrorCategoryMeta(catCode, item.status_code);
  const phaseMeta = getErrorPhaseMeta(item.error_phase);
  const hint = audience === 'admin' ? catMeta.adminHint : catMeta.userHint;

  const lines: string[] = [
    '=== APICloud 异常诊断报告 ===',
    `发生时间: ${formatExactTime(item.created_at)}`,
    `Request ID: ${item.request_id || '—'}`,
    `HTTP 状态: ${item.status_code ?? '—'} · ${catMeta.label} (${catCode})`,
    `执行阶段: ${phaseMeta.label}${item.error_phase ? ` (${item.error_phase})` : ''}`,
    `模型 / 端点: ${item.model || '—'} · ${item.endpoint || '—'}`,
    `总耗时: ${formatDurationMs(item.duration_ms)}`,
  ];

  const keyLabel =
    resolved?.apiKeyLabel ||
    item.api_key_name ||
    (item.api_key_id != null ? `#${item.api_key_id}` : null);
  if (keyLabel) lines.push(`API 密钥: ${keyLabel}`);
  if (item.group_name) {
    lines.push(`路由分组: ${item.group_name}${item.group_id != null ? ` (#${item.group_id})` : ''}`);
  }

  if (audience === 'team' || audience === 'admin') {
    const userParts = [item.username, item.user_email].filter(Boolean);
    if (userParts.length > 0) {
      lines.push(`调用用户: ${userParts.join(' · ')}`);
    } else if (item.user_id != null) {
      lines.push(`调用用户: #${item.user_id}`);
    }
  }

  if (audience === 'admin') {
    if (item.team_name) {
      lines.push(`所属团队: ${item.team_name}${item.team_id != null ? ` (#${item.team_id})` : ''}`);
    }
    const sla = classifySlaBadge(item);
    lines.push(`SLA 归类: ${sla.label}`);
    if (item.upstream_status_code != null) {
      lines.push(`上游状态码: ${item.upstream_status_code}`);
    }
    const accLabel =
      resolved?.accountLabel ||
      item.account_name ||
      (item.account_id != null ? `#${item.account_id}` : null);
    if (accLabel) lines.push(`调度账号: ${accLabel}`);
    const proxyLabel =
      resolved?.proxyLabel ||
      item.proxy_name ||
      (item.proxy_id != null ? `代理 #${item.proxy_id}` : item.account_id != null ? '直连' : null);
    if (proxyLabel) lines.push(`出口代理: ${proxyLabel}`);
    if (item.cf_ray) lines.push(`CF-Ray: ${item.cf_ray}`);
  }

  if (audience !== 'team' && item.client_ip) {
    lines.push(`来源 IP: ${item.client_ip}`);
  }
  if (item.user_agent) {
    lines.push(`客户端 UA: ${item.user_agent}`);
  }

  if (audience === 'admin') {
    lines.push(`内部诊断信息: ${item.internal_message || '—'}`);
    lines.push(`用户侧脱敏文案: ${item.user_safe_message || item.message || '—'}`);
  } else {
    lines.push(`安全诊断信息: ${item.message || item.user_safe_message || '—'}`);
  }

  lines.push(`排查建议: ${hint}`);
  return lines.join('\n');
}
