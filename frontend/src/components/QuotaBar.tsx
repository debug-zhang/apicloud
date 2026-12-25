import { formatUsd, quotaRatio } from '../utils/format';

interface QuotaBarProps {
  label: string;
  used: number;
  limit: number | null;
  compact?: boolean;
}

export function QuotaBar({ label, used, limit, compact = false }: QuotaBarProps) {
  const isUnlimited = limit === null;
  const isBlocked = limit !== null && limit <= 0;
  const ratio = quotaRatio(used, limit);
  const pct = Math.round(ratio * 100);

  let barColor = 'bg-[var(--brand-primary)]';
  if (isBlocked) {
    barColor = 'bg-[var(--sem-gray)]/40';
  } else if (ratio >= 0.95) {
    barColor = 'bg-[var(--sem-red)]';
  } else if (ratio >= 0.8) {
    barColor = 'bg-[var(--sem-amber)]';
  } else if (!isUnlimited && ratio < 0.8) {
    barColor = 'bg-[var(--sem-green)]';
  }

  const valueText = isUnlimited
    ? `${formatUsd(used)} / 不限额`
    : isBlocked
      ? `${formatUsd(used)} / $0（已封禁）`
      : `${formatUsd(used)} / ${formatUsd(limit)} (${pct}%)`;

  return (
    <div className={`quota-bar-track ${compact ? 'text-[11px]' : 'text-[12px]'}`}>
      <span className="font-mono-num font-medium text-[var(--text-secondary)]">{label}</span>
      <div
        role="progressbar"
        aria-label={`${label} 额度使用进度`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={isUnlimited ? undefined : isBlocked ? 100 : Math.min(100, pct)}
        aria-valuetext={valueText}
        className="relative h-2 rounded-full bg-[var(--bg-surface-alt)] overflow-hidden"
      >
        {!isUnlimited && (
          <div
            className={`h-full rounded-full transition-all duration-300 ${barColor}`}
            style={{ width: `${isBlocked ? 100 : Math.min(100, pct)}%` }}
          />
        )}
        {/* Subtle 80% warning tick mark */}
        {!isUnlimited && !isBlocked && (
          <span
            aria-hidden
            className="absolute top-0 bottom-0 w-px bg-[var(--border-strong)] opacity-80"
            style={{ left: '80%' }}
          />
        )}
      </div>
      <span className="font-mono-num text-right text-[var(--text-secondary)] whitespace-nowrap">
        {formatUsd(used)}
        <span className="text-[var(--text-tertiary)]">
          {' / '}
          {isUnlimited ? '∞' : isBlocked ? '$0（已封禁）' : formatUsd(limit)}
        </span>
      </span>
    </div>
  );
}
