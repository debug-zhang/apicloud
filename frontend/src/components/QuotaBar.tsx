import { formatUsd, quotaRawRatio } from '../utils/format';

interface QuotaBarProps {
  label: string;
  used: number;
  limit: number | null;
  compact?: boolean;
}

function formatUsedDisplay(used: number): string {
  if (!Number.isFinite(used) || used <= 0) return '$0.00';
  if (used < 0.01) return '<$0.01';
  return formatUsd(used);
}

export function QuotaBar({ label, used, limit, compact = false }: QuotaBarProps) {
  const isUnlimited = limit === null;
  const isBlocked = limit !== null && limit <= 0;
  const rawRatio = quotaRawRatio(used, limit);
  const rawPct = Math.round(rawRatio * 100);
  const clampedPct = Math.min(100, rawPct);
  const isOverdrawn = !isUnlimited && !isBlocked && rawRatio > 1;

  let barColor = 'bg-[var(--brand-primary)]';
  if (isBlocked) {
    barColor = 'bg-[var(--sem-gray)]/40';
  } else if (rawRatio >= 0.95) {
    barColor = 'bg-[var(--sem-red)]';
  } else if (rawRatio >= 0.8) {
    barColor = 'bg-[var(--sem-amber)]';
  } else if (!isUnlimited && rawRatio < 0.8) {
    barColor = 'bg-[var(--sem-green)]';
  }

  const usedLabel = formatUsedDisplay(used);
  const valueText = isUnlimited
    ? `${usedLabel} / 不限额`
    : isBlocked
      ? `${usedLabel} / $0（已封禁）`
      : isOverdrawn
        ? `${usedLabel} / ${formatUsd(limit)} (${rawPct}% 超额)`
        : `${usedLabel} / ${formatUsd(limit)} (${rawPct}%)`;

  return (
    <div className={`quota-bar-track ${compact ? 'text-[11px]' : 'text-[12px]'}`}>
      <span className="font-mono-num font-medium text-[var(--text-secondary)]">{label}</span>
      <div
        role="progressbar"
        aria-label={`${label} 额度使用进度`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={isUnlimited ? undefined : isBlocked ? 100 : clampedPct}
        aria-valuetext={valueText}
        className="relative h-2.5 min-w-[60px] rounded-full bg-[var(--bg-surface-alt)] border border-[var(--border-hairline)] overflow-hidden"
      >
        {!isUnlimited && (
          <div
            className={`h-full rounded-full transition-[width] duration-300 ease-out ${barColor}`}
            style={{ width: `${isBlocked ? 100 : clampedPct}%` }}
          />
        )}
        {/* Subtle 80% warning tick mark */}
        {!isUnlimited && !isBlocked && (
          <span
            aria-hidden
            className="absolute top-0 bottom-0 w-px bg-[var(--border-strong)] opacity-70"
            style={{ left: '80%' }}
          />
        )}
      </div>
      <span
        title={valueText}
        className="font-mono-num text-right text-[var(--text-secondary)] whitespace-nowrap"
      >
        {usedLabel}
        <span className="text-[var(--text-tertiary)]">
          {' / '}
          {isUnlimited ? '∞' : isBlocked ? '$0（已封禁）' : formatUsd(limit)}
        </span>
        {isOverdrawn && (
          <span className="ml-1 text-[10px] font-semibold text-[var(--sem-red)]">
            ({rawPct}%)
          </span>
        )}
      </span>
    </div>
  );
}
