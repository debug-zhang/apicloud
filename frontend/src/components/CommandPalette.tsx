import { useEffect, useMemo, useState } from 'react';
import { Search } from 'lucide-react';
import { modalStack } from './ModalDialog';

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
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setOpen((v) => !v);
        setQuery('');
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  useEffect(() => {
    if (!open) return;
    const token = Symbol('command-palette');
    modalStack.push(token);
    const prevActive = document.activeElement as HTMLElement | null;
    const onEscape = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && modalStack[modalStack.length - 1] === token) {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      }
    };
    window.addEventListener('keydown', onEscape);
    return () => {
      window.removeEventListener('keydown', onEscape);
      const idx = modalStack.lastIndexOf(token);
      if (idx !== -1) modalStack.splice(idx, 1);
      prevActive?.focus?.();
    };
  }, [open]);

  if (!open) return null;

  const handleInputKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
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
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/45 pt-24 px-4"
      onClick={() => setOpen(false)}
    >
      <div
        className="g-card w-full max-w-lg overflow-hidden"
        style={{ boxShadow: 'var(--shadow-popover)' }}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2.5 px-4 py-3 border-b border-[var(--border-hairline)]">
          <Search className="w-4 h-4 text-[var(--text-tertiary)] shrink-0" />
          <input
            autoFocus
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
        <div className="max-h-72 overflow-y-auto py-1.5">
          {filtered.length === 0 ? (
            <div className="px-4 py-6 text-center text-[13px] text-[var(--text-secondary)]">
              无匹配项
            </div>
          ) : (
            filtered.map((item, idx) => (
              <button
                key={item.id}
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
