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

const TOP_BAR_MAP: Record<NonNullable<KpiCardProps['accent']>, string> = {
  blue: 'bg-[var(--brand-primary)]',
  green: 'bg-[var(--sem-green)]',
  amber: 'bg-[var(--sem-amber)]',
  red: 'bg-[var(--sem-red)]',
  gray: 'bg-[var(--border-strong)]',
};

export function KpiCard({ label, value, unit, subtext, icon, accent = 'blue' }: KpiCardProps) {
  const valueStr = String(value);
  const compactValueSize = valueStr.length >= 14 ? 'text-[18px] xl:text-[20px]' : 'text-[23px] xl:text-[26px]';

  return (
    <div className="g-card relative overflow-hidden p-4 sm:p-5 flex flex-col gap-2 min-w-0">
      <div
        aria-hidden="true"
        className={`absolute inset-x-0 top-0 h-[3px] opacity-80 ${TOP_BAR_MAP[accent]}`}
      />
      <div className="flex items-center justify-between gap-2 min-w-0">
        <span
          title={label}
          className="text-[12px] font-medium text-[var(--text-secondary)] truncate"
        >
          {label}
        </span>
        {icon && (
          <span
            className={`w-8 h-8 rounded-full flex items-center justify-center shrink-0 ${ACCENT_MAP[accent]}`}
          >
            {icon}
          </span>
        )}
      </div>
      <div className="flex items-baseline gap-1.5 min-w-0 flex-wrap">
        <span
          title={valueStr}
          className={`font-mono-num ${compactValueSize} font-semibold tracking-tight leading-tight text-[var(--text-primary)] break-all`}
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
