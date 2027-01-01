import { useState } from 'react';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  CODEX_MODEL_PRESETS,
  CodexConfigModal,
  escapeTomlBasicString,
} from '../../components/CodexConfigModal';
import { CommandPalette, type CommandItem } from '../../components/CommandPalette';
import { ConfirmDialog } from '../../components/ConfirmDialog';
import {
  ModalDialog,
  getFocusableElements,
  hasOpenModals,
  isImeComposing,
  lockBodyScroll,
  modalStack,
  trapFocusOnTab,
} from '../../components/ModalDialog';
import { ToastProvider, useToast } from '../../components/ToastProvider';
import { renderWithProviders } from '../../test/testUtils';

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('ModalDialog: stack, focus trap, scroll lock, IME, backdrop & form submission', () => {
  it('covers focusable helpers, trapFocusOnTab edge cases, lockBodyScroll idempotency & isImeComposing', () => {
    expect(getFocusableElements(null)).toEqual([]);
    expect(isImeComposing({ isComposing: true })).toBe(true);
    expect(isImeComposing({ keyCode: 229 })).toBe(true);
    expect(isImeComposing({ isComposing: false, keyCode: 27 })).toBe(false);

    // Non-Tab or null container is ignored
    const nonTab = new KeyboardEvent('keydown', { key: 'Enter', cancelable: true });
    trapFocusOnTab(nonTab, document.body);
    expect(nonTab.defaultPrevented).toBe(false);
    const tabNull = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
    trapFocusOnTab(tabNull, null);
    expect(tabNull.defaultPrevented).toBe(false);

    // Container with zero focusables prevents default and focuses container
    const emptyBox = document.createElement('div');
    emptyBox.tabIndex = -1;
    document.body.appendChild(emptyBox);
    const tabEmpty = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
    trapFocusOnTab(tabEmpty, emptyBox);
    expect(tabEmpty.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(emptyBox);

    // Container with disabled/aria-hidden + two real buttons
    const box = document.createElement('div');
    const b1 = document.createElement('button');
    const bDisabled = document.createElement('button');
    bDisabled.disabled = true;
    const bHidden = document.createElement('button');
    bHidden.setAttribute('aria-hidden', 'true');
    const b2 = document.createElement('button');
    box.append(b1, bDisabled, bHidden, b2);
    document.body.appendChild(box);
    expect(getFocusableElements(box)).toEqual([b1, b2]);

    // Shift+Tab on first wraps to last; Shift+Tab on second does NOT intercept
    b1.focus();
    const shiftTab = new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, cancelable: true });
    trapFocusOnTab(shiftTab, box);
    expect(shiftTab.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(b2);

    const shiftTabMid = new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, cancelable: true });
    trapFocusOnTab(shiftTabMid, box);
    expect(shiftTabMid.defaultPrevented).toBe(false);

    // Tab on last wraps to first
    b2.focus();
    const fwdTab = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
    trapFocusOnTab(fwdTab, box);
    expect(fwdTab.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(b1);

    // Tab on first does NOT intercept (lets browser move to b2)
    b1.focus();
    const midTab = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
    trapFocusOnTab(midTab, box);
    expect(midTab.defaultPrevented).toBe(false);

    // Nested body scroll lock preserves original overflow and double-unlock is idempotent
    document.body.style.overflow = 'auto';
    const unlock1 = lockBodyScroll();
    expect(document.body.style.overflow).toBe('hidden');
    const unlock2 = lockBodyScroll();
    unlock1();
    unlock1(); // idempotent second call
    expect(document.body.style.overflow).toBe('hidden');
    unlock2();
    expect(document.body.style.overflow).toBe('auto');

    emptyBox.remove();
    box.remove();

    // SSR guard for lockBodyScroll when document is undefined
    vi.stubGlobal('document', undefined);
    const noopUnlock = lockBodyScroll();
    expect(() => noopUnlock()).not.toThrow();
    vi.unstubAllGlobals();
  });

  it('enforces topmost-only Escape on nested modals, restores focus, and guards IME & busy states', () => {
    function NestedHarness() {
      const [openA, setOpenA] = useState(false);
      const [openB, setOpenB] = useState(false);
      const [busyB, setBusyB] = useState(false);
      const [submitted, setSubmitted] = useState(false);

      return (
        <div>
          <button type="button" onClick={() => setOpenA(true)}>
            打开 A
          </button>
          {submitted && <span data-testid="form-submitted">submitted</span>}
          <ModalDialog
            open={openA}
            onClose={() => setOpenA(false)}
            title="外层弹窗 A"
            ariaLabel="外层弹窗 A"
            icon={<span data-testid="icon-a">I</span>}
            footer={
              <button type="button" onClick={() => setOpenB(true)}>
                打开 B
              </button>
            }
          >
            <input aria-label="输入 A" />
          </ModalDialog>
          <ModalDialog
            open={openB}
            onClose={() => setOpenB(false)}
            title="内层弹窗 B"
            ariaLabel="内层弹窗 B"
            busy={busyB}
            onSubmit={(e) => {
              e.preventDefault();
              setSubmitted(true);
            }}
            footer={
              <>
                <button type="button" onClick={() => setBusyB((v) => !v)}>
                  切换忙碌
                </button>
                <button type="submit">提交 B</button>
              </>
            }
          >
            <span>无输入框内容</span>
          </ModalDialog>
        </div>
      );
    }

    render(<NestedHarness />);
    expect(hasOpenModals()).toBe(false);

    const openABtn = screen.getByRole('button', { name: '打开 A' });
    openABtn.focus();
    fireEvent.click(openABtn);

    expect(hasOpenModals()).toBe(true);
    expect(modalStack).toHaveLength(1);
    const dialogA = screen.getByRole('dialog', { name: '外层弹窗 A' });
    expect(dialogA).toHaveAttribute('aria-modal', 'true');
    // Preferred input auto-focused
    expect(document.activeElement).toBe(screen.getByLabelText('输入 A'));

    // Open nested Modal B
    const openBBtn = screen.getByRole('button', { name: '打开 B' });
    openBBtn.focus();
    fireEvent.click(openBBtn);
    expect(modalStack).toHaveLength(2);
    expect(screen.getByRole('dialog', { name: '内层弹窗 B' })).toBeInTheDocument();

    // Form submit inside Modal B
    fireEvent.click(screen.getByRole('button', { name: '提交 B' }));
    expect(screen.getByTestId('form-submitted')).toBeInTheDocument();

    // IME composing Escape must NOT close B
    fireEvent.keyDown(window, { key: 'Escape', isComposing: true });
    expect(screen.getByRole('dialog', { name: '内层弹窗 B' })).toBeInTheDocument();

    // Busy B blocks Escape and backdrop click
    fireEvent.click(screen.getByRole('button', { name: '切换忙碌' }));
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.getByRole('dialog', { name: '内层弹窗 B' })).toBeInTheDocument();
    const dialogBBackdrop = screen.getByRole('dialog', { name: '内层弹窗 B' });
    fireEvent.mouseDown(dialogBBackdrop);
    fireEvent.click(dialogBBackdrop);
    expect(screen.getByRole('dialog', { name: '内层弹窗 B' })).toBeInTheDocument();

    // Unbusy B -> Escape closes ONLY B, leaving A open and restoring focus to openBBtn
    fireEvent.click(screen.getByRole('button', { name: '切换忙碌' }));
    fireEvent.keyDown(window, { key: 'Tab' });
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog', { name: '内层弹窗 B' })).not.toBeInTheDocument();
    expect(screen.getByRole('dialog', { name: '外层弹窗 A' })).toBeInTheDocument();
    expect(modalStack).toHaveLength(1);
    expect(document.activeElement).toBe(openBBtn);

    // Mousedown inside dialog content then click on backdrop must NOT close A
    fireEvent.mouseDown(screen.getByLabelText('输入 A'));
    fireEvent.click(dialogA);
    expect(screen.getByRole('dialog', { name: '外层弹窗 A' })).toBeInTheDocument();

    // Mousedown & click on backdrop closes A and restores focus to openABtn
    fireEvent.mouseDown(dialogA);
    fireEvent.click(dialogA);
    expect(screen.queryByRole('dialog', { name: '外层弹窗 A' })).not.toBeInTheDocument();
    expect(hasOpenModals()).toBe(false);
    expect(document.activeElement).toBe(openABtn);
  });

  it('focuses dialog container when no focusable controls are enabled and tolerates detached prevActive', () => {
    const tempBtn = document.createElement('button');
    document.body.appendChild(tempBtn);
    tempBtn.focus();

    const { unmount } = render(
      <ModalDialog open onClose={() => {}} title="纯文本忙碌" ariaLabel="纯文本忙碌" busy>
        <p>正在处理</p>
      </ModalDialog>,
    );
    const dialog = screen.getByRole('dialog', { name: '纯文本忙碌' });
    expect(dialog.contains(document.activeElement)).toBe(true);
    // Click inside dialog card stops propagation
    fireEvent.click(screen.getByText('正在处理'));
    expect(dialog).toBeInTheDocument();

    // Detach previous active element before closing -> focus restore safely skips
    tempBtn.remove();
    unmount();
  });
});

describe('ConfirmDialog: danger focus, busy guard & double-click prevention', () => {
  it('focuses cancel button on danger mode, confirms/cancels cleanly, and ignores Escape when busy', () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();

    const { rerender } = render(
      <ConfirmDialog
        open={false}
        title="删除团队"
        description="确定删除该团队吗？"
        danger
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    rerender(
      <ConfirmDialog
        open
        title="删除团队"
        description="确定删除该团队吗？"
        danger
        confirmLabel="永久删除"
        cancelLabel="再想想"
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );
    const cancelBtn = screen.getByRole('button', { name: '再想想' });
    expect(document.activeElement).toBe(cancelBtn);

    // Tab focus trap & IME Escape ignored
    fireEvent.keyDown(window, { key: 'Tab' });
    fireEvent.keyDown(window, { key: 'Escape', keyCode: 229 });
    expect(onCancel).not.toHaveBeenCalled();

    // Backdrop click cancels
    const backdrop = screen.getByRole('dialog', { name: '删除团队' });
    fireEvent.mouseDown(backdrop);
    fireEvent.click(backdrop);
    expect(onCancel).toHaveBeenCalledTimes(1);

    // Escape cancels when top of stack and not busy
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onCancel).toHaveBeenCalledTimes(2);

    // Non-top modal does not react to Escape
    const topToken = Symbol('above-confirm');
    modalStack.push(topToken);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onCancel).toHaveBeenCalledTimes(2);
    modalStack.pop();

    // Clicking inside dialog body does not close it
    fireEvent.click(screen.getByText('确定删除该团队吗？'));
    expect(onCancel).toHaveBeenCalledTimes(2);

    // Busy on initial open focuses container directly (all buttons disabled -> 0 focusables)
    rerender(
      <ConfirmDialog
        open={false}
        title="删除团队"
        description="确定删除该团队吗？"
        danger
        busy
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );
    rerender(
      <ConfirmDialog
        open
        title="删除团队"
        description="确定删除该团队吗？"
        danger
        busy
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );
    expect(screen.getByRole('button', { name: '处理中…' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '取消' })).toBeDisabled();
    fireEvent.keyDown(window, { key: 'Escape' });
    fireEvent.mouseDown(screen.getByRole('dialog', { name: '删除团队' }));
    fireEvent.click(screen.getByRole('dialog', { name: '删除团队' }));
    expect(onCancel).toHaveBeenCalledTimes(2);
    expect(screen.getByRole('button', { name: '处理中…' })).toBeDisabled();
  });

  it('prevents duplicate submissions for both async pending promises, sync ticks & throwing handlers', async () => {
    // 1. Async promise deduplication
    let resolveConfirm!: () => void;
    const asyncConfirm = vi.fn(
      () =>
        new Promise<void>((res) => {
          resolveConfirm = res;
        }),
    );
    const { rerender } = render(
      <ConfirmDialog
        open
        title="重置配额"
        description="确认重置"
        onConfirm={asyncConfirm}
        onCancel={() => {}}
      />,
    );
    // Non-danger focuses confirm button by default
    const confirmBtn = screen.getByRole('button', { name: '确认' });
    expect(document.activeElement).toBe(confirmBtn);

    fireEvent.click(confirmBtn);
    fireEvent.click(confirmBtn);
    fireEvent.click(confirmBtn);
    expect(asyncConfirm).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveConfirm();
      await Promise.resolve();
    });
    fireEvent.click(confirmBtn);
    expect(asyncConfirm).toHaveBeenCalledTimes(2);

    // 2. Sync double-click guard released on microtask
    const syncConfirm = vi.fn();
    rerender(
      <ConfirmDialog
        open
        title="同步操作"
        description="确认"
        onConfirm={syncConfirm}
        onCancel={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole('button', { name: '确认' }));
    fireEvent.click(screen.getByRole('button', { name: '确认' }));
    expect(syncConfirm).toHaveBeenCalledTimes(1);
    await Promise.resolve();
    fireEvent.click(screen.getByRole('button', { name: '确认' }));
    expect(syncConfirm).toHaveBeenCalledTimes(2);

    // 3. Throwing handler releases submittingRef cleanly
    let attempts = 0;
    const throwingConfirm = vi.fn(() => {
      attempts += 1;
      if (attempts === 1) throw new Error('sync boom');
    });
    rerender(
      <ConfirmDialog
        open
        title="抛错恢复"
        description="确认"
        onConfirm={throwingConfirm}
        onCancel={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole('button', { name: '确认' }));
    fireEvent.click(screen.getByRole('button', { name: '确认' }));
    expect(throwingConfirm).toHaveBeenCalledTimes(2);
  });
});

describe('CommandPalette: Cmd/Ctrl+K, modalStack suppression, search & keyboard nav', () => {
  const items: CommandItem[] = [
    { id: 'status', label: '通道状态监控', section: '公共视图', route: 'status' },
    { id: 'me-keys', label: '我的 API Key', section: '工作台', route: 'me-keys' },
    { id: 'admin-users', label: '用户与额度', section: '管理员控制台', route: 'admin-users' },
  ];

  it('toggles via Cmd+K/Ctrl+K and custom event, suppresses when another modal is open, and navigates via keyboard', () => {
    const onSelect = vi.fn();
    render(
      <div>
        <button type="button">触发前按钮</button>
        <CommandPalette items={items} onSelect={onSelect} />
      </div>,
    );
    const triggerBtn = screen.getByRole('button', { name: '触发前按钮' });
    triggerBtn.focus();

    // Suppressed when another modal is on modalStack
    const blocker = Symbol('other-modal');
    modalStack.push(blocker);
    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    window.dispatchEvent(new CustomEvent('apicloud:open-command-palette'));
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    modalStack.pop();

    // IME composing ignored
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true, isComposing: true });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Open via Ctrl+K -> input auto-focuses after prevActive is recorded
    fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
    expect(screen.getByRole('dialog', { name: '快速跳转命令面板' })).toBeInTheDocument();
    const input = screen.getByRole('combobox');
    expect(document.activeElement).toBe(input);
    expect(screen.getAllByRole('option')).toHaveLength(3);

    // ArrowDown -> index 1, ArrowUp -> index 0, ArrowUp wraps -> index 2
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    expect(screen.getAllByRole('option')[1]).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(input, { key: 'ArrowUp' });
    expect(screen.getAllByRole('option')[0]).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(input, { key: 'ArrowUp' });
    expect(screen.getAllByRole('option')[2]).toHaveAttribute('aria-selected', 'true');

    // Mouse hover highlights option
    fireEvent.mouseEnter(screen.getAllByRole('option')[1]);
    expect(screen.getAllByRole('option')[1]).toHaveAttribute('aria-selected', 'true');

    // IME Enter does not select
    fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
    expect(onSelect).not.toHaveBeenCalled();

    // Enter selects highlighted route, closes palette & restores focus to triggerBtn
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(onSelect).toHaveBeenCalledWith('me-keys');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(document.activeElement).toBe(triggerBtn);

    // Reopen via custom event, verify input auto-focuses, filter by section, handle empty match & Tab/Esc/backdrop
    act(() => {
      window.dispatchEvent(new CustomEvent('apicloud:open-command-palette'));
    });
    const input2 = screen.getByRole('combobox');
    expect(document.activeElement).toBe(input2);
    fireEvent.change(input2, { target: { value: '管理员' } });
    expect(screen.getAllByRole('option')).toHaveLength(1);
    expect(screen.getByRole('option')).toHaveTextContent('用户与额度');

    // Empty filter match + arrows/enter do not crash
    fireEvent.change(input2, { target: { value: '不存在的页面' } });
    expect(screen.getByText('无匹配项')).toBeInTheDocument();
    fireEvent.keyDown(input2, { key: 'ArrowDown' });
    fireEvent.keyDown(input2, { key: 'ArrowUp' });
    fireEvent.keyDown(input2, { key: 'Enter' });
    expect(onSelect).toHaveBeenCalledTimes(1);

    // Tab focus trap, non-top Escape ignored, non-special key ignored, inside click ignored, then Escape closes & restores focus
    fireEvent.keyDown(input2, { key: 'a' });
    fireEvent.click(input2);
    const aboveToken = Symbol('above-palette');
    modalStack.push(aboveToken);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.getByRole('dialog', { name: '快速跳转命令面板' })).toBeInTheDocument();
    modalStack.pop();

    fireEvent.keyDown(window, { key: 'Tab' });
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(modalStack).toHaveLength(0);
    expect(document.body.style.overflow).toBe('');
    expect(document.activeElement).toBe(triggerBtn);

    // Reopen via Cmd+K, click option directly, and test backdrop close + toggle off
    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    fireEvent.click(screen.getAllByRole('option')[0]);
    expect(onSelect).toHaveBeenLastCalledWith('status');

    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    const dlg = screen.getByRole('dialog', { name: '快速跳转命令面板' });
    fireEvent.mouseDown(dlg);
    fireEvent.click(dlg);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });
});

describe('CodexConfigModal: TOML escaping, model selector, shell safety & clipboard feedback', () => {
  it('escapes all TOML basic string control characters and strips CR/LF', () => {
    expect(escapeTomlBasicString('a\\b"c\td\be\ff\rg\nh\x01\x7fz')).toBe(
      'a\\\\b\\"c\\td\\be\\ffgh\\u0001\\u007fz',
    );
  });

  it('renders warning banner for placeholder key, fills concrete key without leaking into shell cmd, and handles copy success/failure', async () => {
    vi.useFakeTimers();
    const onClose = vi.fn();

    // 1. Placeholder warning state
    const { rerender } = renderWithProviders(
      <CodexConfigModal
        open
        onClose={onClose}
        apiBaseUrl="https://gw.example.com/v1///"
      />,
    );
    expect(screen.getByText(/当前未指定具体 API Key/)).toBeInTheDocument();
    expect(screen.queryByText(/API Key 明文仅在创建时展示一次/)).not.toBeInTheDocument();
    expect(screen.getByText(/experimental_bearer_token = "sk-your-apicloud-key"/)).toBeInTheDocument();
    expect(
      screen.getByText(/model_catalog_url = "https:\/\/gw\.example\.com\/backend-api\/codex\/models"/),
    ).toBeInTheDocument();
    expect(screen.getByText(/supports_websockets = true/)).toBeInTheDocument();
    expect(screen.getByText(/websocket_connect_timeout_ms = 5000/)).toBeInTheDocument();
    expect(screen.getByText(/静态模型表会覆盖网关实时目录/)).toBeInTheDocument();
    expect(
      screen.getByText("bash <(curl -fsSL 'https://gw.example.com/codex-apicloud-setup.sh')"),
    ).toBeInTheDocument();

    // Switch model preset
    const select = screen.getByLabelText('选择默认模型');
    fireEvent.change(select, { target: { value: CODEX_MODEL_PRESETS[4] } });
    expect(screen.getByText(`model = "${CODEX_MODEL_PRESETS[4]}"`, { exact: false })).toBeInTheDocument();

    // Copy TOML success -> shows 已复制 -> resets after 1800ms
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: { writeText },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '复制配置' }));
      await Promise.resolve();
    });
    expect(writeText).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: '已复制' })).toBeInTheDocument();

    // Copy script command replaces copiedKey and resets timer
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '复制命令' }));
      await Promise.resolve();
    });
    expect(writeText).toHaveBeenLastCalledWith(
      "bash <(curl -fsSL 'https://gw.example.com/codex-apicloud-setup.sh')",
    );
    await act(async () => {
      vi.advanceTimersByTime(1900);
    });
    expect(screen.queryByRole('button', { name: '已复制' })).not.toBeInTheDocument();

    // 2. Concrete key mode + shell single-quote escaping + clipboard failure toast
    rerender(
      <CodexConfigModal
        open
        onClose={onClose}
        apiBaseUrl="https://team's.example.com/v1"
        keyHint='sk-live-"secret"'
      />,
    );
    expect(screen.getByText(/已自动将您的 API Key 填充至下方配置文件/)).toBeInTheDocument();
    expect(
      screen.getByText(/experimental_bearer_token = "sk-live-\\"secret\\""/),
    ).toBeInTheDocument();
    // Plaintext key MUST NOT appear in shell command (R2-086)
    const scriptPre = screen.getByText(/bash <\(curl -fsSL/);
    expect(scriptPre.textContent).not.toContain('sk-live');
    expect(scriptPre.textContent).toContain("team'\\''s.example.com");

    // Simulate clipboard failure (both clipboard API & execCommand fail)
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: { writeText: vi.fn().mockRejectedValue(new Error('denied')) },
    });
    Object.defineProperty(document, 'execCommand', {
      configurable: true,
      writable: true,
      value: vi.fn().mockReturnValue(false),
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '复制配置' }));
      await Promise.resolve();
    });
    expect(screen.getByRole('alert')).toHaveTextContent('无法访问剪贴板，请手动选中上方内容复制');

    // Repeated /v1 and uppercase /V1 suffixes normalize cleanly to bare origin & base_url
    for (const badBase of [
      'https://gw.example.com/v1/v1',
      'https://gw.example.com/V1',
      'https://gw.example.com/v1/V1///',
    ]) {
      rerender(<CodexConfigModal open onClose={onClose} apiBaseUrl={badBase} />);
      expect(
        screen.getByText("bash <(curl -fsSL 'https://gw.example.com/codex-apicloud-setup.sh')"),
      ).toBeInTheDocument();
      expect(
        screen.getByText(/base_url = "https:\/\/gw\.example\.com\/v1"/),
      ).toBeInTheDocument();
      expect(
        screen.getByText(/model_catalog_url = "https:\/\/gw\.example\.com\/backend-api\/codex\/models"/),
      ).toBeInTheDocument();
    }

    // Bare hostname `http://v1` and `/v1-proxy` subpath must NOT be stripped
    rerender(<CodexConfigModal open onClose={onClose} apiBaseUrl="http://v1" />);
    expect(
      screen.getByText("bash <(curl -fsSL 'http://v1/codex-apicloud-setup.sh')"),
    ).toBeInTheDocument();
    expect(screen.getByText(/base_url = "http:\/\/v1\/v1"/)).toBeInTheDocument();
    expect(
      screen.getByText(/model_catalog_url = "http:\/\/v1\/backend-api\/codex\/models"/),
    ).toBeInTheDocument();

    rerender(<CodexConfigModal open onClose={onClose} apiBaseUrl="https://gw.example.com/v1-proxy" />);
    expect(
      screen.getByText("bash <(curl -fsSL 'https://gw.example.com/v1-proxy/codex-apicloud-setup.sh')"),
    ).toBeInTheDocument();
    expect(screen.getByText(/base_url = "https:\/\/gw\.example\.com\/v1-proxy\/v1"/)).toBeInTheDocument();

    // Close modal cleans state & footer close button triggers onClose
    const closeButtons = screen.getAllByRole('button', { name: '关闭' });
    fireEvent.click(closeButtons[closeButtons.length - 1]);
    expect(onClose).toHaveBeenCalledTimes(1);

    rerender(<CodexConfigModal open={false} onClose={onClose} />);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Default apiBaseUrl + unmount while copy reset timer is still pending
    const rDefault = renderWithProviders(<CodexConfigModal open onClose={onClose} />);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      writable: true,
      value: { writeText: vi.fn().mockResolvedValue(undefined) },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '复制配置' }));
      await Promise.resolve();
    });
    rDefault.unmount();
  });
});

describe('ToastProvider: kinds, auto-dismiss, manual close, stacking eviction & default context', () => {
  it('supports default context outside ToastProvider without throwing', () => {
    function BareProbe() {
      const t = useToast();
      return (
        <button
          type="button"
          onClick={() => {
            t.toast('a');
            t.success('b');
            t.error('c');
          }}
        >
          trigger
        </button>
      );
    }
    render(<BareProbe />);
    expect(() => fireEvent.click(screen.getByRole('button', { name: 'trigger' }))).not.toThrow();
  });

  it('pushes info/success/error toasts, enforces max 4 stack eviction, supports manual close & auto-dismiss timers', () => {
    vi.useFakeTimers();

    function ToastHarness() {
      const t = useToast();
      return (
        <div>
          <button type="button" onClick={() => t.toast('普通通知')}>
            push-info
          </button>
          <button type="button" onClick={() => t.success('保存成功')}>
            push-success
          </button>
          <button type="button" onClick={() => t.error(new Error('接口报错'))}>
            push-err-obj
          </button>
          <button type="button" onClick={() => t.error('non-error', '兜底错误提示')}>
            push-err-fallback
          </button>
          <button type="button" onClick={() => t.error(null)}>
            push-err-default
          </button>
        </div>
      );
    }

    const { unmount } = render(
      <ToastProvider>
        <ToastHarness />
      </ToastProvider>,
    );

    // Push 5 toasts -> oldest (#1 普通通知) evicted, max 4 kept
    fireEvent.click(screen.getByRole('button', { name: 'push-info' }));
    fireEvent.click(screen.getByRole('button', { name: 'push-success' }));
    fireEvent.click(screen.getByRole('button', { name: 'push-err-obj' }));
    fireEvent.click(screen.getByRole('button', { name: 'push-err-fallback' }));
    fireEvent.click(screen.getByRole('button', { name: 'push-err-default' }));

    expect(screen.queryByText('普通通知')).not.toBeInTheDocument();
    expect(screen.getByText('保存成功')).toBeInTheDocument();
    expect(screen.getByText('接口报错')).toBeInTheDocument();
    expect(screen.getByText('兜底错误提示')).toBeInTheDocument();
    expect(screen.getByText('操作失败，请稍后重试')).toBeInTheDocument();
    expect(screen.getAllByRole('alert')).toHaveLength(3);
    expect(screen.getAllByRole('status')).toHaveLength(1);

    // Manual close dismisses targeted toast immediately
    const closeBtns = screen.getAllByRole('button', { name: '关闭提示' });
    fireEvent.click(closeBtns[1]); // closes '接口报错'
    expect(screen.queryByText('接口报错')).not.toBeInTheDocument();

    // After 3200ms success toast auto-dismisses while error toasts remain until 5000ms
    act(() => {
      vi.advanceTimersByTime(3300);
    });
    expect(screen.queryByText('保存成功')).not.toBeInTheDocument();
    expect(screen.getByText('兜底错误提示')).toBeInTheDocument();

    act(() => {
      vi.advanceTimersByTime(1800);
    });
    expect(screen.queryByText('兜底错误提示')).not.toBeInTheDocument();
    expect(screen.queryByText('操作失败，请稍后重试')).not.toBeInTheDocument();

    // Push one more and unmount cleanly to cover timer cleanup effect
    fireEvent.click(screen.getByRole('button', { name: 'push-info' }));
    expect(screen.getByText('普通通知')).toBeInTheDocument();
    unmount();
  });
});
