import type { ReactNode } from 'react';

interface EmptyStateProps {
  icon: ReactNode;
  title: string;
  description: string;
  action?: ReactNode;
}

export function EmptyState({ icon, title, description, action }: EmptyStateProps) {
  return (
    <div
      role="status"
      className="flex flex-col items-center justify-center text-center py-12 px-6 gap-2.5"
    >
      <div className="w-11 h-11 rounded-2xl bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] flex items-center justify-center">
        {icon}
      </div>
      <h3 className="text-[14px] font-medium text-[var(--text-primary)]">{title}</h3>
      <p className="text-[12px] text-[var(--text-secondary)] max-w-md leading-relaxed">
        {description}
      </p>
      {action && <div className="mt-2">{action}</div>}
    </div>
  );
}
