import { useEffect, useState } from 'react';
import { formatExactTime, formatRelativeTime } from '../utils/format';

const FUTURE_TICK_WINDOW_MS = 24 * 60 * 60_000;

function nextFutureTickDelayMs(remainingMs: number): number {
  if (remainingMs <= 60_000) return 1_000;
  if (remainingMs <= 3_600_000) return 15_000;
  return 60_000;
}

export function RelativeTime({
  iso,
  className = '',
  futureOnly = false,
  expiredText = '即将恢复',
}: {
  iso?: string | null;
  className?: string;
  futureOnly?: boolean;
  expiredText?: string;
}) {
  const [, setTick] = useState(0);

  useEffect(() => {
    if (!iso) return;
    const ts = Date.parse(iso);
    if (!Number.isFinite(ts)) return;
    const initialRemaining = ts - Date.now();
    if (initialRemaining <= 0 || initialRemaining >= FUTURE_TICK_WINDOW_MS) return;

    let timer: ReturnType<typeof setTimeout> | null = null;
    const scheduleNext = () => {
      const rem = ts - Date.now();
      if (rem <= 0 || rem >= FUTURE_TICK_WINDOW_MS) return;
      const delay = Math.min(nextFutureTickDelayMs(rem), Math.max(50, rem));
      timer = setTimeout(() => {
        setTick((n) => n + 1);
        scheduleNext();
      }, delay);
    };
    scheduleNext();

    return () => {
      if (timer !== null) clearTimeout(timer);
    };
  }, [iso]);

  if (!iso) {
    return <span className={className}>—</span>;
  }
  const parsedTs = Date.parse(iso);
  const label =
    futureOnly && Number.isFinite(parsedTs) && parsedTs <= Date.now()
      ? expiredText
      : formatRelativeTime(iso);
  return (
    <time
      dateTime={iso}
      title={formatExactTime(iso)}
      className={className}
    >
      {label}
    </time>
  );
}
