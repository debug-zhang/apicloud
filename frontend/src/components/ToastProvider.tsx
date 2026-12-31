import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { AlertCircle, CheckCircle2, Info, X } from 'lucide-react';

type ToastKind = 'success' | 'error' | 'info';

interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

interface ToastContextValue {
  toast: (message: string, kind?: ToastKind) => void;
  success: (message: string) => void;
  error: (err: unknown, fallback?: string) => void;
}

const ToastContext = createContext<ToastContextValue>({
  toast: () => {},
  success: () => {},
  error: () => {},
});

let nextToastId = 1;

export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([]);
  const timersRef = useRef<Map<number, ReturnType<typeof setTimeout>>>(new Map());

  const dismiss = useCallback((id: number) => {
    const timer = timersRef.current.get(id);
    if (timer) {
      clearTimeout(timer);
      timersRef.current.delete(id);
    }
    setItems((prev) => prev.filter((t) => t.id !== id));
  }, []);

  useEffect(() => {
    const timers = timersRef.current;
    return () => {
      timers.forEach((timer) => clearTimeout(timer));
      timers.clear();
    };
  }, []);

  const toast = useCallback(
    (message: string, kind: ToastKind = 'info') => {
      const id = nextToastId++;
      setItems((prev) => {
        const next = [...prev.slice(-3), { id, kind, message }];
        // Clean timers for any evicted oldest toasts
        if (prev.length >= 4) {
          const keptIds = new Set(next.map((t) => t.id));
          prev.forEach((old) => {
            if (!keptIds.has(old.id)) {
              const oldTimer = timersRef.current.get(old.id);
              if (oldTimer) {
                clearTimeout(oldTimer);
                timersRef.current.delete(old.id);
              }
            }
          });
        }
        return next;
      });
      const timer = setTimeout(() => dismiss(id), kind === 'error' ? 5000 : 3200);
      timersRef.current.set(id, timer);
    },
    [dismiss],
  );

  const success = useCallback((message: string) => toast(message, 'success'), [toast]);
  const error = useCallback(
    (err: unknown, fallback = '操作失败，请稍后重试') => {
      const msg = err instanceof Error && err.message ? err.message : fallback;
      toast(msg, 'error');
    },
    [toast],
  );

  return (
    <ToastContext.Provider value={{ toast, success, error }}>
      {children}
      <div
        aria-live="polite"
        className="fixed bottom-5 right-5 z-[60] flex flex-col gap-2 max-w-sm w-[calc(100vw-2.5rem)] pointer-events-none"
      >
        {items.map((item) => {
          const styles =
            item.kind === 'success'
              ? 'border-[var(--sem-green)]/30 bg-[var(--bg-surface)] text-[var(--text-primary)]'
              : item.kind === 'error'
                ? 'border-[var(--sem-red)]/40 bg-[var(--bg-surface)] text-[var(--text-primary)]'
                : 'border-[var(--border-strong)] bg-[var(--bg-surface)] text-[var(--text-primary)]';
          const Icon =
            item.kind === 'success' ? CheckCircle2 : item.kind === 'error' ? AlertCircle : Info;
          const iconColor =
            item.kind === 'success'
              ? 'text-[var(--sem-green)]'
              : item.kind === 'error'
                ? 'text-[var(--sem-red)]'
                : 'text-[var(--brand-primary)]';
          return (
            <div
              key={item.id}
              role={item.kind === 'error' ? 'alert' : 'status'}
              className={`g-modal-enter pointer-events-auto flex items-start gap-2.5 px-4 py-3 rounded-2xl border text-[13px] ${styles}`}
              style={{ boxShadow: 'var(--shadow-popover)' }}
            >
              <Icon className={`w-4 h-4 mt-0.5 shrink-0 ${iconColor}`} />
              <span className="flex-1 leading-snug break-words">{item.message}</span>
              <button
                type="button"
                onClick={() => dismiss(item.id)}
                className="p-0.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer shrink-0"
                aria-label="关闭提示"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            </div>
          );
        })}
      </div>
    </ToastContext.Provider>
  );
}

export function useToast() {
  return useContext(ToastContext);
}
