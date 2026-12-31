interface SwitchProps {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  ariaLabel?: string;
}

/**
 * Material Design 3 pill switch with WCAG AA non-text contrast in both Light and Dark themes.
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
      className="relative inline-flex h-6 w-11 shrink-0 items-center rounded-full border transition-colors duration-200 ease-out cursor-pointer disabled:opacity-50"
      style={{
        backgroundColor: checked ? 'var(--brand-primary)' : 'var(--switch-off-bg)',
        borderColor: checked ? 'var(--brand-primary)' : 'var(--switch-off-border)',
      }}
    >
      <span
        className={`inline-block h-4 w-4 transform rounded-full transition-transform duration-200 ease-[cubic-bezier(0.22,1,0.36,1)] shadow-xs ${
          checked ? 'translate-x-[22px]' : 'translate-x-[3px]'
        }`}
        style={{
          backgroundColor: checked ? 'var(--switch-thumb-on)' : 'var(--switch-thumb-off)',
        }}
      />
    </button>
  );
}
