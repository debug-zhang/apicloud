import { formatExactTime, formatRelativeTime } from '../utils/format';

export function RelativeTime({
  iso,
  className = '',
}: {
  iso?: string | null;
  className?: string;
}) {
  if (!iso) {
    return <span className={className}>—</span>;
  }
  return (
    <time
      dateTime={iso}
      title={formatExactTime(iso)}
      className={className}
    >
      {formatRelativeTime(iso)}
    </time>
  );
}
