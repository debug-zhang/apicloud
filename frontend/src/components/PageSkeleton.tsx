export type SkeletonVariant = 'dashboard' | 'table' | 'form' | 'auth';

export function PageSkeleton({
  variant,
  cards = 4,
  rows = 4,
}: {
  variant?: SkeletonVariant;
  cards?: number;
  rows?: number;
}) {
  const effectiveCards =
    variant === 'table' || variant === 'form' || variant === 'auth' ? 0 : cards;
  const effectiveRows = variant === 'auth' ? 3 : rows;

  if (variant === 'auth') {
    return (
      <div className="max-w-md mx-auto mt-10" aria-busy="true" aria-label="正在加载页面">
        <div className="g-card p-6 sm:p-8 flex flex-col gap-4">
          <div className="g-skeleton h-7 w-36" />
          <div className="g-skeleton h-4 w-56" />
          <div className="g-skeleton h-10 w-full mt-2" />
          <div className="g-skeleton h-10 w-full" />
          <div className="g-skeleton h-10 w-full rounded-full mt-2" />
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-6" aria-busy="true" aria-label="正在加载内容">
      <div className="flex flex-col gap-2">
        <div className="g-skeleton h-7 w-48" />
        <div className="g-skeleton h-4 w-72 max-w-full" />
      </div>

      {effectiveCards > 0 && (
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
          {Array.from({ length: effectiveCards }).map((_, idx) => (
            <div key={idx} className="g-card p-5 flex flex-col gap-3">
              <div className="g-skeleton h-3.5 w-24" />
              <div className="g-skeleton h-7 w-28" />
              <div className="g-skeleton h-3 w-36" />
            </div>
          ))}
        </div>
      )}

      {effectiveRows > 0 && (
        <div className="g-card p-5 flex flex-col gap-3">
          <div className="g-skeleton h-5 w-40 mb-1" />
          {Array.from({ length: effectiveRows }).map((_, idx) => (
            <div key={idx} className="g-skeleton h-10 w-full" />
          ))}
        </div>
      )}
    </div>
  );
}

export function TableRowsSkeleton({ cols, rows = 4 }: { cols: number; rows?: number }) {
  return (
    <>
      {Array.from({ length: rows }).map((_, rowIdx) => (
        <tr key={rowIdx}>
          {Array.from({ length: cols }).map((__, colIdx) => (
            <td key={colIdx} className="py-3 px-4">
              <div className="g-skeleton h-4 w-full max-w-[160px]" />
            </td>
          ))}
        </tr>
      ))}
    </>
  );
}
