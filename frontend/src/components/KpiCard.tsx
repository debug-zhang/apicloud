import type { ReactNode } from 'react';

interface KpiCardProps {
  label: string;
  value: string | number;
  unit?: string;
  subtext?: string;
  icon?: ReactNode;
  accent?: 'blue' | 'green' | 'amber' | 'red' | 'gray';
}

const ACCENT_MAP: Record<NonNullable<KpiCardProps['accent']>, string> = {
  blue: 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]',
  green: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]',
  amber: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]',
  red: 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]',
  gray: 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]',
};

export function KpiCard({ label, value, unit, subtext, icon, accent = 'blue' }: KpiCardProps) {
  const valueStr = String(value);
  const compactValueSize = valueStr.length >= 14 ? 'text-[18px] xl:text-[20px]' : 'text-[22px] xl:text-[24px]';

  return (
    <div className="g-card p-4 flex flex-col gap-2 min-w-0 transition-colors hover:border-[var(--border-strong)]">
      <div className="flex items-center justify-between gap-2 min-w-0">
        <span
          title={label}
          className="text-[12px] font-medium tracking-wide text-[var(--text-secondary)] truncate"
        >
          {label}
        </span>
        {icon && (
          <span
            className={`w-7 h-7 rounded-full flex items-center justify-center shrink-0 ${ACCENT_MAP[accent]}`}
          >
            {icon}
          </span>
        )}
      </div>
      <div className="flex items-baseline gap-1.5 min-w-0 flex-wrap">
        <span
          title={valueStr}
          className={`font-mono-num ${compactValueSize} font-semibold leading-tight text-[var(--text-primary)] break-all`}
        >
          {value}
        </span>
        {unit && (
          <span className="text-[12px] font-normal text-[var(--text-secondary)] shrink-0">{unit}</span>
        )}
      </div>
      <div
        title={subtext}
        className="text-[12px] text-[var(--text-tertiary)] truncate min-h-[18px]"
      >
        {subtext ?? ''}
      </div>
    </div>
  );
}
