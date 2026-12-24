import { useI18n, type I18nKey } from '../i18n';

const STYLE_MAP: Record<string, { bg: string; dot: string; key: I18nKey }> = {
  active: {
    bg: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]',
    dot: 'bg-[var(--sem-green)]',
    key: 'statusNormal',
  },
  normal: {
    bg: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]',
    dot: 'bg-[var(--sem-green)]',
    key: 'statusNormal',
  },
  quota_paused: {
    bg: 'bg-[var(--sem-indigo-bg)] text-[var(--sem-indigo)]',
    dot: 'bg-[var(--sem-indigo)]',
    key: 'statusQuotaPaused',
  },
  temp_unschedulable: {
    bg: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]',
    dot: 'bg-[var(--sem-amber)]',
    key: 'statusTempUnschedulable',
  },
  rate_limited: {
    bg: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]',
    dot: 'bg-[var(--sem-amber)]',
    key: 'statusRateLimited',
  },
  overloaded: {
    bg: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]',
    dot: 'bg-[var(--sem-amber)]',
    key: 'statusOverloaded',
  },
  error: {
    bg: 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]',
    dot: 'bg-[var(--sem-red)]',
    key: 'statusError',
  },
  disabled: {
    bg: 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]',
    dot: 'bg-[var(--sem-gray)]',
    key: 'statusDisabled',
  },
  paused: {
    bg: 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]',
    dot: 'bg-[var(--sem-gray)]',
    key: 'statusDisabled',
  },
  schedulable_off: {
    bg: 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]',
    dot: 'bg-[var(--sem-gray)]',
    key: 'statusSchedulableOff',
  },
  inactive_or_expired: {
    bg: 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]',
    dot: 'bg-[var(--sem-gray)]',
    key: 'statusDisabled',
  },
};

export function AccountStatusBadge({ status }: { status: string }) {
  const { t } = useI18n();
  const cfg = STYLE_MAP[status.toLowerCase()] ?? STYLE_MAP.disabled;
  return (
    <span
      className={`inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[12px] font-medium whitespace-nowrap ${cfg.bg}`}
    >
      <span className={`w-1.5 h-1.5 rounded-full ${cfg.dot}`} />
      {t(cfg.key)}
    </span>
  );
}
