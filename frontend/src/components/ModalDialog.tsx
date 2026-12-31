import { useEffect, useRef, type FormEvent, type ReactNode } from 'react';
import { X } from 'lucide-react';

// Stack of currently open dialogs (ModalDialog, ConfirmDialog, CommandPalette, MobileDrawer)
// so Escape and Focus Trap only operate on the topmost one.
export const modalStack: symbol[] = [];

export function hasOpenModals(): boolean {
  return modalStack.length > 0;
}

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([disabled]):not([type="hidden"])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(', ');

export function getFocusableElements(container: HTMLElement | null): HTMLElement[] {
  if (!container) return [];
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (el) => !el.hasAttribute('disabled') && el.getAttribute('aria-hidden') !== 'true',
  );
}

export function trapFocusOnTab(e: KeyboardEvent, container: HTMLElement | null): void {
  if (e.key !== 'Tab' || !container) return;
  const focusables = getFocusableElements(container);
  if (focusables.length === 0) {
    e.preventDefault();
    container.focus();
    return;
  }
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  const active = document.activeElement as HTMLElement | null;
  if (e.shiftKey) {
    if (!active || active === first || !container.contains(active)) {
      e.preventDefault();
      last.focus();
    }
  } else if (!active || active === last || !container.contains(active)) {
    e.preventDefault();
    first.focus();
  }
}

let bodyLockCount = 0;
let savedBodyOverflow = '';

export function resetModalStateForTest(): void {
  modalStack.length = 0;
  bodyLockCount = 0;
  savedBodyOverflow = '';
  if (typeof document !== 'undefined') {
    document.body.style.overflow = '';
  }
}

export function lockBodyScroll(): () => void {
  if (typeof document === 'undefined') return () => {};
  if (bodyLockCount === 0) {
    savedBodyOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
  }
  bodyLockCount += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    bodyLockCount = Math.max(0, bodyLockCount - 1);
    if (bodyLockCount === 0) {
      document.body.style.overflow = savedBodyOverflow;
    }
  };
}

export function isImeComposing(e: { isComposing?: boolean; keyCode?: number }): boolean {
  return Boolean(e.isComposing) || e.keyCode === 229;
}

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
 * with topmost-only Escape-key dismissal, IME guard, Focus Trap, body scroll lock,
 * mousedown backdrop check, and safe focus restoration.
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
  const backdropMouseDownRef = useRef(false);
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
    const unlockScroll = lockBodyScroll();
    const prevActive = document.activeElement as HTMLElement | null;

    // Focus the first focusable field/control inside the dialog if available, otherwise container.
    const focusables = getFocusableElements(dialogRef.current);
    const firstPreferred =
      focusables.find((el) => el.matches('input, select, textarea')) ?? focusables[0];
    if (firstPreferred) {
      firstPreferred.focus();
    } else {
      dialogRef.current?.focus();
    }

    const onKeyDown = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (modalStack[modalStack.length - 1] !== token) return;
      if (e.key === 'Escape' && !busyRef.current) {
        e.preventDefault();
        e.stopPropagation();
        onCloseRef.current();
      } else if (e.key === 'Tab') {
        trapFocusOnTab(e, dialogRef.current);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      unlockScroll();
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      if (prevActive && prevActive.isConnected) {
        prevActive.focus();
      }
    };
  }, [open]);

  if (!open) return null;

  const inner = (
    <>
      <div className="px-5 sm:px-6 py-4 border-b border-[var(--border-hairline)] flex items-center justify-between gap-3 shrink-0">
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

      <div className="px-5 sm:px-6 py-4 sm:py-5 overflow-y-auto flex-1 flex flex-col gap-4">
        {children}
      </div>

      {footer && (
        <div className="px-5 sm:px-6 py-3.5 border-t border-[var(--border-hairline)] bg-[var(--bg-surface)] flex flex-wrap items-center justify-end gap-2 shrink-0">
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
      className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/45 backdrop-blur-[3px] p-3 sm:p-4"
      onMouseDown={(e) => {
        backdropMouseDownRef.current = e.target === e.currentTarget;
      }}
      onClick={(e) => {
        if (backdropMouseDownRef.current && e.target === e.currentTarget && !busy) {
          onClose();
        }
        backdropMouseDownRef.current = false;
      }}
    >
      {onSubmit ? (
        <form
          onSubmit={onSubmit}
          className={`g-card g-modal-enter w-full ${maxWidth} rounded-[22px] flex flex-col max-h-[90dvh] sm:max-h-[85vh] overflow-hidden outline-none`}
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
          className={`g-card g-modal-enter w-full ${maxWidth} rounded-[22px] flex flex-col max-h-[90dvh] sm:max-h-[85vh] overflow-hidden outline-none`}
          style={{ boxShadow: 'var(--shadow-popover)' }}
          onClick={(e) => e.stopPropagation()}
        >
          {inner}
        </div>
      )}
    </div>
  );
}
