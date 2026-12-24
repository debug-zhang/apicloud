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
  return (
    <div className="g-card p-4 flex flex-col gap-2 transition-colors hover:border-[var(--border-strong)]">
      <div className="flex items-center justify-between gap-2">
        <span className="text-[12px] font-medium tracking-wide text-[var(--text-secondary)] truncate">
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
      <div className="flex items-baseline gap-1.5">
        <span className="font-mono-num text-[24px] font-semibold leading-tight text-[var(--text-primary)]">
          {value}
        </span>
        {unit && (
          <span className="text-[12px] font-normal text-[var(--text-secondary)]">{unit}</span>
        )}
      </div>
      <div className="text-[12px] text-[var(--text-tertiary)] truncate min-h-[18px]">
        {subtext ?? ''}
      </div>
    </div>
  );
}
