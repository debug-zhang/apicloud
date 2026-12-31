import { useEffect, useRef, type ReactNode } from 'react';
import { AlertTriangle, X } from 'lucide-react';
import {
  getFocusableElements,
  isImeComposing,
  lockBodyScroll,
  modalStack,
  trapFocusOnTab,
} from './ModalDialog';

interface ConfirmDialogProps {
  open: boolean;
  title: string;
  description: ReactNode;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
  busy?: boolean;
  onConfirm: () => void | Promise<void>;
  onCancel: () => void;
}

export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel = '确认',
  cancelLabel = '取消',
  danger = false,
  busy = false,
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const backdropMouseDownRef = useRef(false);
  const onCancelRef = useRef(onCancel);
  const busyRef = useRef(busy);
  const dangerRef = useRef(danger);
  const submittingRef = useRef(false);

  useEffect(() => {
    onCancelRef.current = onCancel;
    busyRef.current = busy;
    dangerRef.current = danger;
    if (!busy) {
      submittingRef.current = false;
    }
  });

  useEffect(() => {
    if (!open) {
      submittingRef.current = false;
      return;
    }
    const token = Symbol('confirm-modal');
    modalStack.push(token);
    const unlockScroll = lockBodyScroll();
    const prevActive = document.activeElement as HTMLElement | null;

    const focusables = getFocusableElements(dialogRef.current);
    // Focus cancel button first for danger actions to prevent accidental double-Enter
    const targetFocus = dangerRef.current
      ? focusables[focusables.length - 2] ?? focusables[0]
      : focusables[focusables.length - 1];
    if (targetFocus) {
      targetFocus.focus();
    } else {
      dialogRef.current?.focus();
    }

    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (modalStack[modalStack.length - 1] !== token) return;
      if (e.key === 'Escape' && !busyRef.current) {
        e.preventDefault();
        e.stopPropagation();
        onCancelRef.current();
      } else if (e.key === 'Tab') {
        trapFocusOnTab(e, dialogRef.current);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      unlockScroll();
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      if (prevActive && prevActive.isConnected) {
        prevActive.focus();
      }
    };
  }, [open]);

  if (!open) return null;

  const handleConfirmClick = () => {
    if (busyRef.current || submittingRef.current) return;
    submittingRef.current = true;
    try {
      const res = onConfirm();
      if (res && typeof (res as Promise<void>).finally === 'function') {
        void (res as Promise<void>).finally(() => {
          submittingRef.current = false;
        });
      } else if (!busyRef.current) {
        // Release guard on next microtask if caller manages sync confirm without busy prop
        queueMicrotask(() => {
          if (!busyRef.current) submittingRef.current = false;
        });
      }
    } catch {
      submittingRef.current = false;
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={title}
      className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/45 backdrop-blur-[3px] p-3 sm:p-4"
      onMouseDown={(e) => {
        backdropMouseDownRef.current = e.target === e.currentTarget;
      }}
      onClick={(e) => {
        if (backdropMouseDownRef.current && e.target === e.currentTarget && !busy) {
          onCancel();
        }
        backdropMouseDownRef.current = false;
      }}
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        className="g-card g-modal-enter w-full max-w-md rounded-[22px] p-5 sm:p-6 flex flex-col gap-4 max-h-[90dvh] overflow-y-auto outline-none"
        style={{ boxShadow: 'var(--shadow-popover)' }}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-2.5">
            {danger && (
              <span className="w-9 h-9 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)] flex items-center justify-center shrink-0">
                <AlertTriangle className="w-4 h-4" />
              </span>
            )}
            <h2 className="text-[16px] font-semibold text-[var(--text-primary)]">{title}</h2>
          </div>
          <button
            type="button"
            aria-label="关闭"
            disabled={busy}
            onClick={onCancel}
            className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer disabled:opacity-50"
          >
            <X className="w-4 h-4" />
          </button>
        </div>
        <div className="text-[13px] text-[var(--text-secondary)] leading-relaxed">{description}</div>
        <div className="flex items-center justify-end gap-2 pt-2">
          <button
            type="button"
            disabled={busy}
            onClick={onCancel}
            className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={handleConfirmClick}
            className={`px-4 py-2 text-[13px] cursor-pointer transition-colors disabled:opacity-50 ${
              danger ? 'g-btn-danger' : 'g-btn-primary'
            }`}
          >
            {busy ? '处理中…' : confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
