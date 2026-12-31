import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { Search } from 'lucide-react';
import { hasOpenModals, isImeComposing, lockBodyScroll, modalStack, trapFocusOnTab } from './ModalDialog';

export interface CommandItem {
  id: string;
  label: string;
  section: string;
  route: string;
}

interface CommandPaletteProps {
  items: CommandItem[];
  onSelect: (route: string) => void;
}

export function CommandPalette({ items, onSelect }: CommandPaletteProps) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [activeIdx, setActiveIdx] = useState(0);
  const openRef = useRef(open);
  openRef.current = open;
  const backdropMouseDownRef = useRef(false);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const itemRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const listboxId = useId();

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return items;
    return items.filter(
      (i) => i.label.toLowerCase().includes(q) || i.section.toLowerCase().includes(q),
    );
  }, [items, query]);

  useEffect(() => {
    setActiveIdx(0);
  }, [query, open]);

  useEffect(() => {
    if (!open) return;
    const el = itemRefs.current[activeIdx];
    el?.scrollIntoView?.({ block: 'nearest' });
  }, [activeIdx, open, filtered.length]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        // Suppress opening CommandPalette when another modal/dialog is open to avoid discarding unsaved edits
        if (!openRef.current && hasOpenModals()) {
          return;
        }
        e.preventDefault();
        setOpen((v) => !v);
        setQuery('');
      }
    };
    const onOpenEvent = () => {
      if (!openRef.current && hasOpenModals()) return;
      setOpen(true);
      setQuery('');
    };
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('apicloud:open-command-palette', onOpenEvent);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('apicloud:open-command-palette', onOpenEvent);
    };
  }, []);

  useEffect(() => {
    if (!open) return;
    const token = Symbol('command-palette');
    modalStack.push(token);
    const unlockScroll = lockBodyScroll();
    const prevActive = document.activeElement as HTMLElement | null;
    inputRef.current?.focus();
    const onDialogKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (modalStack[modalStack.length - 1] !== token) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      } else if (e.key === 'Tab') {
        trapFocusOnTab(e, dialogRef.current);
      }
    };
    window.addEventListener('keydown', onDialogKey);
    return () => {
      window.removeEventListener('keydown', onDialogKey);
      unlockScroll();
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      if (prevActive && prevActive.isConnected) {
        prevActive.focus();
      }
    };
  }, [open]);

  if (!open) return null;

  const activeItem = filtered[activeIdx];
  const activeOptionId = activeItem ? `${listboxId}-opt-${activeItem.id}` : undefined;

  const handleInputKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (isImeComposing(e.nativeEvent)) return;
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (filtered.length > 0) setActiveIdx((i) => (i + 1) % filtered.length);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (filtered.length > 0) setActiveIdx((i) => (i - 1 + filtered.length) % filtered.length);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      const target = filtered[activeIdx];
      if (target) {
        onSelect(target.route);
        setOpen(false);
      }
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="快速跳转命令面板"
      className="fixed inset-0 z-50 flex items-start justify-center bg-slate-950/45 backdrop-blur-[3px] pt-16 sm:pt-24 px-3 sm:px-4"
      onMouseDown={(e) => {
        backdropMouseDownRef.current = e.target === e.currentTarget;
      }}
      onClick={(e) => {
        if (backdropMouseDownRef.current && e.target === e.currentTarget) {
          setOpen(false);
        }
        backdropMouseDownRef.current = false;
      }}
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        className="g-card g-modal-enter w-full max-w-lg rounded-[20px] overflow-hidden outline-none"
        style={{ boxShadow: 'var(--shadow-popover)' }}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2.5 px-4 py-3 border-b border-[var(--border-hairline)]">
          <Search className="w-4 h-4 text-[var(--text-tertiary)] shrink-0" />
          <input
            ref={inputRef}
            role="combobox"
            aria-expanded="true"
            aria-autocomplete="list"
            aria-controls={listboxId}
            aria-activedescendant={activeOptionId}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={handleInputKeyDown}
            placeholder="输入页面名称快速跳转（↑↓ 选择，Enter 确认）…"
            className="w-full bg-transparent outline-none text-[14px] text-[var(--text-primary)]"
          />
          <kbd className="text-[11px] font-mono-num px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)]">
            ESC
          </kbd>
        </div>
        <div
          id={listboxId}
          role="listbox"
          aria-label="可跳转页面"
          className="max-h-72 overflow-y-auto py-1.5"
        >
          {filtered.length === 0 ? (
            <div className="px-4 py-6 text-center text-[13px] text-[var(--text-secondary)]">
              无匹配项
            </div>
          ) : (
            filtered.map((item, idx) => (
              <button
                key={item.id}
                id={`${listboxId}-opt-${item.id}`}
                ref={(el) => {
                  itemRefs.current[idx] = el;
                }}
                role="option"
                aria-selected={idx === activeIdx}
                type="button"
                onMouseEnter={() => setActiveIdx(idx)}
                onClick={() => {
                  onSelect(item.route);
                  setOpen(false);
                }}
                className={`w-full px-4 py-2.5 text-left flex items-center justify-between cursor-pointer transition-colors ${
                  idx === activeIdx
                    ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                    : 'hover:bg-[var(--bg-surface-alt)] text-[var(--text-primary)]'
                }`}
              >
                <span className="text-[13px] font-medium">{item.label}</span>
                <span className="text-[11px] text-[var(--text-tertiary)]">{item.section}</span>
              </button>
            ))
          )}
        </div>
      </div>
    </div>
  );
}
