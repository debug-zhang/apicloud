import { AlertCircle, Check, Copy, Info, Layers, Server, ShieldAlert, User } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import type { ErrorLogItem } from '../types';
import {
  buildDiagnosticReport,
  classifySlaBadge,
  type DiagnosticAudience,
  diagnosticToneBadgeClass,
  getErrorCategoryMeta,
  getErrorPhaseMeta,
  resolveErrorCategoryCode,
  summarizeUserAgent,
} from '../utils/errorDiagnostics';
import { copyToClipboard, formatDurationMs, formatExactTime } from '../utils/format';
import { ModalDialog } from './ModalDialog';
import { RelativeTime } from './RelativeTime';
import { useToast } from './ToastProvider';

interface ErrorDiagnosticModalProps {
  item: ErrorLogItem | null;
  audience: DiagnosticAudience;
  onClose: () => void;
  resolvedAccountLabel?: string;
  resolvedProxyLabel?: string;
  resolvedApiKeyLabel?: string;
}

function CopyChip({
  label,
  value,
  copiedKey,
  onCopy,
}: {
  label: string;
  value: string;
  copiedKey: string | null;
  onCopy: (key: string, text: string, label: string) => void;
}) {
  const isCopied = copiedKey === label;
  return (
    <button
      type="button"
      onClick={() => onCopy(label, value, label)}
      title={`复制 ${label}`}
      className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-[var(--bg-surface-alt)] hover:bg-[var(--bg-surface-hover)] border border-[var(--border-hairline)] text-[11px] font-mono-num text-[var(--text-primary)] transition-colors cursor-pointer max-w-full"
    >
      <span className="text-[var(--text-tertiary)] shrink-0">{label}:</span>
      <span className="truncate max-w-[260px]">{value}</span>
      {isCopied ? (
        <Check className="w-3 h-3 text-[var(--sem-green)] shrink-0" />
      ) : (
        <Copy className="w-3 h-3 text-[var(--text-tertiary)] shrink-0" />
      )}
    </button>
  );
}

export function ErrorDiagnosticModal({
  item,
  audience,
  onClose,
  resolvedAccountLabel,
  resolvedProxyLabel,
  resolvedApiKeyLabel,
}: ErrorDiagnosticModalProps) {
  const toast = useToast();
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (copyTimerRef.current !== null) {
        clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    };
  }, []);

  useEffect(() => {
    if (copyTimerRef.current !== null) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
    setCopiedKey(null);
  }, [item?.id]);

  const handleCopy = async (key: string, text: string, label: string) => {
    const ok = await copyToClipboard(text);
    if (!mountedRef.current) return;
    if (ok) {
      if (copyTimerRef.current !== null) {
        clearTimeout(copyTimerRef.current);
      }
      setCopiedKey(key);
      toast.success(`已复制${label}`);
      copyTimerRef.current = setTimeout(() => {
        copyTimerRef.current = null;
        if (mountedRef.current) {
          setCopiedKey((prev) => (prev === key ? null : prev));
        }
      }, 1500);
    } else {
      toast.error(`复制${label}失败，请手动选中复制`);
    }
  };

  if (!item) {
    return (
      <ModalDialog open={false} onClose={onClose} title="异常诊断详情" ariaLabel="异常诊断详情">
        <div />
      </ModalDialog>
    );
  }

  const catCode = resolveErrorCategoryCode(item);
  const catMeta = getErrorCategoryMeta(catCode, item.status_code);
  const phaseMeta = getErrorPhaseMeta(item.error_phase);
  const slaMeta = audience === 'admin' ? classifySlaBadge(item) : null;
  const hintText = audience === 'admin' ? catMeta.adminHint : catMeta.userHint;

  const apiKeyLabel =
    resolvedApiKeyLabel ||
    item.api_key_name ||
    (item.api_key_id != null ? `#${item.api_key_id}` : '—');
  const groupLabel =
    item.group_name || (item.group_id != null ? `分组 #${item.group_id}` : '—');
  const accountLabel =
    resolvedAccountLabel ||
    item.account_name ||
    (item.account_id != null ? `#${item.account_id}` : '—');
  const proxyLabel =
    resolvedProxyLabel ||
    item.proxy_name ||
    (item.proxy_id != null
      ? `代理 #${item.proxy_id}`
      : item.account_id != null
        ? '直连'
        : '—');
  const userPrimary = item.username || item.user_email || (item.user_id != null ? `#${item.user_id}` : '—');
  const userSecondary = item.username && item.user_email ? item.user_email : null;
  const safeMessage =
    audience === 'admin'
      ? item.user_safe_message || item.message || '—'
      : item.message || item.user_safe_message || '—';
  const internalMessage = item.internal_message || safeMessage;

  const copyFullReport = () => {
    const report = buildDiagnosticReport(item, audience, {
      ...(audience === 'admin'
        ? {
            accountLabel: accountLabel !== '—' ? accountLabel : undefined,
            proxyLabel: proxyLabel !== '—' ? proxyLabel : undefined,
          }
        : {}),
      apiKeyLabel: apiKeyLabel !== '—' ? apiKeyLabel : undefined,
    });
    void handleCopy('report', report, '完整诊断报告');
  };

  return (
    <ModalDialog
      open={Boolean(item)}
      onClose={onClose}
      title="异常诊断详情"
      icon={<ShieldAlert className="w-5 h-5 text-[var(--sem-red)] shrink-0" />}
      ariaLabel="异常诊断详情"
      maxWidth="max-w-2xl"
      footer={
        <>
          <button
            type="button"
            onClick={copyFullReport}
            className="g-btn-tonal px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            {copiedKey === 'report' ? <Check className="w-4 h-4" /> : <Copy className="w-4 h-4" />}
            复制诊断报告
          </button>
          <button
            type="button"
            onClick={onClose}
            className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
          >
            关闭
          </button>
        </>
      }
    >
      <div className="flex flex-col gap-4">
        {/* Summary status banner */}
        <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-3.5 flex flex-col gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <span
              className={`font-mono-num text-[12px] font-semibold px-2.5 py-0.5 rounded-full ${diagnosticToneBadgeClass(catMeta.tone)}`}
            >
              {item.status_code ?? '—'} · {catMeta.label}
            </span>
            <span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface)] border border-[var(--border-hairline)] text-[var(--text-secondary)]">
              {catCode}
            </span>
            {slaMeta && (
              <span
                title={slaMeta.description}
                className={`text-[11px] px-2 py-0.5 rounded-full font-medium ${diagnosticToneBadgeClass(slaMeta.tone)}`}
              >
                {slaMeta.label}
              </span>
            )}
            {audience === 'admin' && item.upstream_status_code != null && (
              <span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface)] border border-[var(--border-hairline)] text-[var(--text-secondary)]">
                上游 HTTP {item.upstream_status_code}
              </span>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[12px] text-[var(--text-secondary)] font-mono-num">
            <span>{formatExactTime(item.created_at)}</span>
            <span className="text-[var(--text-tertiary)]">
              (<RelativeTime iso={item.created_at} />)
            </span>
            <span>· 耗时 {formatDurationMs(item.duration_ms)}</span>
            <span>· {phaseMeta.label}</span>
          </div>
        </div>

        {/* Actionable troubleshooting guidance */}
        <div className="rounded-xl border border-[var(--brand-primary)]/25 bg-[var(--brand-primary-subtle)]/50 px-3.5 py-3 flex items-start gap-2.5">
          <Info className="w-4 h-4 text-[var(--brand-primary)] shrink-0 mt-0.5" />
          <div className="flex flex-col gap-0.5 text-[12px]">
            <span className="font-semibold text-[var(--text-primary)]">归因解读与排查建议</span>
            <span className="text-[var(--text-secondary)] leading-relaxed">{hintText}</span>
            {slaMeta && (
              <span className="text-[11px] text-[var(--text-tertiary)] mt-0.5">
                SLA 说明：{slaMeta.description}
              </span>
            )}
          </div>
        </div>

        {/* Trace ID chips */}
        {(item.request_id || (audience === 'admin' && item.cf_ray)) && (
          <div className="flex flex-wrap items-center gap-2">
            {item.request_id && (
              <CopyChip
                label="Request ID"
                value={item.request_id}
                copiedKey={copiedKey}
                onCopy={(k, v, l) => void handleCopy(k, v, l)}
              />
            )}
            {audience === 'admin' && item.cf_ray && (
              <CopyChip
                label="CF-Ray"
                value={item.cf_ray}
                copiedKey={copiedKey}
                onCopy={(k, v, l) => void handleCopy(k, v, l)}
              />
            )}
          </div>
        )}

        {/* Structured metadata cards */}
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
          {/* Request & routing context */}
          <div className="rounded-xl border border-[var(--border-hairline)] p-3.5 flex flex-col gap-2 text-[12px]">
            <div className="flex items-center gap-1.5 font-semibold text-[var(--text-primary)]">
              <Layers className="w-3.5 h-3.5 text-[var(--text-secondary)]" />
              请求与路由上下文
            </div>
            <dl className="grid grid-cols-[74px_1fr] gap-y-1.5 gap-x-2">
              <dt className="text-[var(--text-tertiary)]">目标模型</dt>
              <dd className="font-mono-num text-[var(--text-primary)] break-all">{item.model || '—'}</dd>
              <dt className="text-[var(--text-tertiary)]">请求端点</dt>
              <dd className="font-mono-num text-[var(--text-primary)] break-all">{item.endpoint || '—'}</dd>
              <dt className="text-[var(--text-tertiary)]">执行阶段</dt>
              <dd className="text-[var(--text-primary)]" title={phaseMeta.description}>
                {phaseMeta.label}
                {item.error_phase ? (
                  <span className="ml-1 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                    ({item.error_phase})
                  </span>
                ) : null}
              </dd>
              <dt className="text-[var(--text-tertiary)]">API 密钥</dt>
              <dd className="text-[var(--text-primary)] break-all">{apiKeyLabel}</dd>
              <dt className="text-[var(--text-tertiary)]">路由分组</dt>
              <dd className="text-[var(--text-primary)] break-all">{groupLabel}</dd>
            </dl>
          </div>

          {/* Caller / client context */}
          <div className="rounded-xl border border-[var(--border-hairline)] p-3.5 flex flex-col gap-2 text-[12px]">
            <div className="flex items-center gap-1.5 font-semibold text-[var(--text-primary)]">
              <User className="w-3.5 h-3.5 text-[var(--text-secondary)]" />
              {audience === 'member' ? '客户端环境' : '调用方与客户端'}
            </div>
            <dl className="grid grid-cols-[74px_1fr] gap-y-1.5 gap-x-2">
              {audience !== 'member' && (
                <>
                  <dt className="text-[var(--text-tertiary)]">调用成员</dt>
                  <dd className="text-[var(--text-primary)] break-all">
                    <div>{userPrimary}</div>
                    {userSecondary && (
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                        {userSecondary}
                      </div>
                    )}
                  </dd>
                </>
              )}
              {audience === 'admin' && (
                <>
                  <dt className="text-[var(--text-tertiary)]">所属团队</dt>
                  <dd className="text-[var(--text-primary)] break-all">
                    {item.team_name || (item.team_id != null ? `团队 #${item.team_id}` : '—')}
                  </dd>
                </>
              )}
              {audience !== 'team' && (
                <>
                  <dt className="text-[var(--text-tertiary)]">来源 IP</dt>
                  <dd className="font-mono-num text-[var(--text-primary)] break-all">
                    {item.client_ip || '—'}
                  </dd>
                </>
              )}
              <dt className="text-[var(--text-tertiary)]">客户端标识</dt>
              <dd className="text-[var(--text-primary)] break-all">
                <div>{summarizeUserAgent(item.user_agent)}</div>
                {item.user_agent && summarizeUserAgent(item.user_agent) !== item.user_agent && (
                  <div className="font-mono-num text-[11px] text-[var(--text-tertiary)] mt-0.5 break-all">
                    {item.user_agent}
                  </div>
                )}
              </dd>
            </dl>
          </div>
        </div>

        {/* Admin-only upstream dispatch info */}
        {audience === 'admin' && (
          <div className="rounded-xl border border-[var(--border-hairline)] p-3.5 flex flex-col gap-2 text-[12px]">
            <div className="flex items-center gap-1.5 font-semibold text-[var(--text-primary)]">
              <Server className="w-3.5 h-3.5 text-[var(--text-secondary)]" />
              上游号池与出口代理
            </div>
            <dl className="grid grid-cols-1 sm:grid-cols-2 gap-x-4 gap-y-1.5">
              <div className="flex items-baseline gap-2">
                <dt className="text-[var(--text-tertiary)] shrink-0 w-[68px]">调度账号</dt>
                <dd className="text-[var(--text-primary)] font-medium break-all">
                  {accountLabel}
                  {item.account_id != null && item.account_name && (
                    <span className="ml-1 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                      #{item.account_id}
                    </span>
                  )}
                </dd>
              </div>
              <div className="flex items-baseline gap-2">
                <dt className="text-[var(--text-tertiary)] shrink-0 w-[68px]">出口代理</dt>
                <dd className="font-mono-num text-[var(--text-primary)] break-all">
                  {proxyLabel}
                  {item.proxy_id != null && item.proxy_name && (
                    <span className="ml-1 text-[11px] text-[var(--text-tertiary)]">
                      #{item.proxy_id}
                    </span>
                  )}
                </dd>
              </div>
            </dl>
          </div>
        )}

        {/* Diagnostic message blocks */}
        {audience === 'admin' ? (
          <div className="flex flex-col gap-3">
            <div className="flex flex-col gap-1.5">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[12px] font-semibold text-[var(--text-primary)] inline-flex items-center gap-1.5">
                  <AlertCircle className="w-3.5 h-3.5 text-[var(--sem-red)]" />
                  内部完整诊断信息
                </span>
                {internalMessage !== '—' && (
                  <button
                    type="button"
                    onClick={() => void handleCopy('internal_message', internalMessage, '内部诊断信息')}
                    className="text-[11px] text-[var(--brand-primary)] hover:underline inline-flex items-center gap-1 cursor-pointer"
                  >
                    {copiedKey === 'internal_message' ? (
                      <Check className="w-3 h-3" />
                    ) : (
                      <Copy className="w-3 h-3" />
                    )}
                    复制原文
                  </button>
                )}
              </div>
              <pre className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/60 p-3 text-[12px] font-mono-num text-[var(--text-primary)] whitespace-pre-wrap break-words max-h-56 overflow-y-auto">
                {internalMessage}
              </pre>
            </div>
            {safeMessage !== '—' && safeMessage !== internalMessage && (
              <div className="flex flex-col gap-1">
                <span className="text-[12px] font-medium text-[var(--text-secondary)]">
                  返回给调用方的安全脱敏信息
                </span>
                <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] px-3 py-2 text-[12px] text-[var(--text-secondary)] break-words">
                  {safeMessage}
                </div>
              </div>
            )}
          </div>
        ) : (
          <div className="flex flex-col gap-1.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[12px] font-semibold text-[var(--text-primary)] inline-flex items-center gap-1.5">
                <AlertCircle className="w-3.5 h-3.5 text-[var(--sem-red)]" />
                安全诊断详情
              </span>
              {safeMessage !== '—' && (
                <button
                  type="button"
                  onClick={() => void handleCopy('safe_message', safeMessage, '诊断信息')}
                  className="text-[11px] text-[var(--brand-primary)] hover:underline inline-flex items-center gap-1 cursor-pointer"
                >
                  {copiedKey === 'safe_message' ? (
                    <Check className="w-3 h-3" />
                  ) : (
                    <Copy className="w-3 h-3" />
                  )}
                  复制原文
                </button>
              )}
            </div>
            <pre className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/60 p-3 text-[12px] font-mono-num text-[var(--text-primary)] whitespace-pre-wrap break-words max-h-48 overflow-y-auto">
              {safeMessage}
            </pre>
          </div>
        )}
      </div>
    </ModalDialog>
  );
}
