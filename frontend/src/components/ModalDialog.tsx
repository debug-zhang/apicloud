import { useEffect, useRef, type FormEvent, type ReactNode } from 'react';
import { X } from 'lucide-react';

// Stack of currently open dialogs (ModalDialog & ConfirmDialog) so Escape only dismisses the topmost one.
export const modalStack: symbol[] = [];

interface ModalDialogProps {
  open: boolean;
  onClose: () => void;
  title: ReactNode;
  icon?: ReactNode;
  ariaLabel: string;
  maxWidth?: string;
  busy?: boolean;
  onSubmit?: (e: FormEvent<HTMLFormElement>) => void;
  footer?: ReactNode;
  children: ReactNode;
}

/**
 * Unified Material 3 three-part Dialog: sticky header, scrollable body, sticky footer,
 * with topmost-only Escape-key dismissal and stable focus restoration.
 */
export function ModalDialog({
  open,
  onClose,
  title,
  icon,
  ariaLabel,
  maxWidth = 'max-w-2xl',
  busy = false,
  onSubmit,
  footer,
  children,
}: ModalDialogProps) {
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const onCloseRef = useRef(onClose);
  const busyRef = useRef(busy);

  useEffect(() => {
    onCloseRef.current = onClose;
    busyRef.current = busy;
  });

  useEffect(() => {
    if (!open) return;
    const token = Symbol('modal');
    modalStack.push(token);
    const prevActive = document.activeElement as HTMLElement | null;
    dialogRef.current?.focus();

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !busyRef.current && modalStack[modalStack.length - 1] === token) {
        e.preventDefault();
        e.stopPropagation();
        onCloseRef.current();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      prevActive?.focus?.();
    };
  }, [open]);

  if (!open) return null;

  const inner = (
    <>
      <div className="px-6 py-4 border-b border-[var(--border-hairline)] flex items-center justify-between gap-3 shrink-0">
        <div className="flex items-center gap-2 text-[17px] font-semibold min-w-0">
          {icon}
          <span className="truncate">{title}</span>
        </div>
        <button
          type="button"
          aria-label="关闭"
          disabled={busy}
          onClick={onClose}
          className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer shrink-0 disabled:opacity-50"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <div className="px-6 py-5 overflow-y-auto flex-1 flex flex-col gap-4">
        {children}
      </div>

      {footer && (
        <div className="px-6 py-3.5 border-t border-[var(--border-hairline)] bg-[var(--bg-surface)] flex items-center justify-end gap-2 shrink-0">
          {footer}
        </div>
      )}
    </>
  );

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={ariaLabel}
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
      onClick={() => !busy && onClose()}
    >
      {onSubmit ? (
        <form
          onSubmit={onSubmit}
          className={`g-card w-full ${maxWidth} flex flex-col max-h-[85vh] overflow-hidden outline-none`}
          style={{ boxShadow: 'var(--shadow-popover)' }}
          onClick={(e) => e.stopPropagation()}
        >
          <div ref={dialogRef} tabIndex={-1} className="flex flex-col flex-1 min-h-0 outline-none">
            {inner}
          </div>
        </form>
      ) : (
        <div
          ref={dialogRef}
          tabIndex={-1}
          className={`g-card w-full ${maxWidth} flex flex-col max-h-[85vh] overflow-hidden outline-none`}
          style={{ boxShadow: 'var(--shadow-popover)' }}
          onClick={(e) => e.stopPropagation()}
        >
          {inner}
        </div>
      )}
    </div>
  );
}
