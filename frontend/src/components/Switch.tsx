interface SwitchProps {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  ariaLabel?: string;
}

/**
 * Material Design 3 pill switch with high-contrast thumb in both Light and True Dark themes.
 */
export function Switch({ checked, onChange, disabled = false, ariaLabel }: SwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex h-6 w-11 shrink-0 items-center rounded-full transition-colors cursor-pointer disabled:opacity-50 ${
        checked
          ? 'bg-[var(--brand-primary)]'
          : 'bg-[var(--border-strong)]'
      }`}
    >
      <span
        className={`inline-block h-4 w-4 transform rounded-full transition-transform shadow-sm ${
          checked
            ? 'translate-x-6 bg-white dark:bg-[#0b1f3a]'
            : 'translate-x-1 bg-white dark:bg-[#e3e3e3]'
        }`}
      />
    </button>
  );
}
