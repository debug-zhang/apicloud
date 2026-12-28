import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AccountStatusBadge } from '../../components/AccountStatusBadge';
import { EmptyState } from '../../components/EmptyState';
import { KpiCard } from '../../components/KpiCard';
import { PageSkeleton, TableRowsSkeleton } from '../../components/PageSkeleton';
import {
  PulseMatrix,
  deriveErrorViewState,
  successRateColorClass,
} from '../../components/PulseMatrix';
import { QuotaBar } from '../../components/QuotaBar';
import { RelativeTime } from '../../components/RelativeTime';
import { Switch } from '../../components/Switch';
import {
  createChannelMonitorResponse,
  renderWithProviders,
} from '../../test/testUtils';

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('PulseMatrix: view states, pulse slots, dense/avg modes & aggregated errors', () => {
  it('verifies deriveErrorViewState and successRateColorClass boundaries', () => {
    expect(deriveErrorViewState(false, null)).toBe('ok');
    expect(deriveErrorViewState(true, null)).toBe('ok');
    expect(deriveErrorViewState(true, new Error('net'))).toBe('stale');
    expect(deriveErrorViewState(false, new Error('net'))).toBe('empty_error');

    expect(successRateColorClass(1, false)).toContain('--text-tertiary');
    expect(successRateColorClass(0, false)).toContain('--text-tertiary');
    expect(successRateColorClass(0.99, true)).toContain('--sem-green');
    expect(successRateColorClass(0.95, true)).toContain('--sem-amber');
    expect(successRateColorClass(0.949, true)).toContain('--sem-red');
    expect(successRateColorClass(0, true)).toContain('--sem-red');
  });

  it('renders empty_error state with and without retry button & fallback message', () => {
    const onRetry = vi.fn();
    const { rerender } = render(
      <PulseMatrix error={new Error('upstream down')} isFetching onRetry={onRetry} />,
    );
    expect(screen.getByText('暂时无法加载通道健康状态')).toBeInTheDocument();
    expect(screen.getByText('upstream down')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(onRetry).toHaveBeenCalledTimes(1);

    rerender(<PulseMatrix error={new Error('')} />);
    expect(screen.getByText('服务暂时不可达，请稍后重试。')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '重试' })).not.toBeInTheDocument();
  });

  it('renders empty models fallback when data is undefined or has no models/timeline', () => {
    const { rerender } = render(<PulseMatrix />);
    expect(screen.getByText('暂无通道监控数据')).toBeInTheDocument();

    rerender(<PulseMatrix data={createChannelMonitorResponse({ models: [], errors: [] })} />);
    expect(screen.getByText('暂无通道监控数据')).toBeInTheDocument();

    // Non-array timeline & errors defensive fallback
    const malformed = createChannelMonitorResponse({
      range: '3d',
      ttft_metric_kind: 'avg',
      models: [
        {
          ...createChannelMonitorResponse().models[0],
          ttft_avg_ms: 280,
          timeline: undefined as unknown as [],
        },
      ],
      errors: undefined as unknown as [],
    });
    rerender(<PulseMatrix data={malformed} />);
    expect(screen.getByText('280ms')).toBeInTheDocument();
    expect(screen.getByText('暂无时段明细')).toBeInTheDocument();
  });

  it('renders stale banner, active/empty/dense slots, row/slot selection, avg TTFT & aggregated errors', () => {
    const onRetry = vi.fn();
    const denseSlots = Array.from({ length: 36 }, (_, i) => ({
      ts: i === 0 ? '' : `2026-04-01T08:${String(i).padStart(2, '0')}:00.000Z`,
      state: i % 3 === 0 ? ('empty' as const) : ('active' as const),
      score: i % 3 === 0 ? null : i % 2 === 0 ? 100 : 20,
      requests: i % 3 === 0 ? 0 : 10,
      errors: i % 3 === 0 ? 0 : i % 2 === 0 ? 0 : 8,
      success_rate: i % 3 === 0 ? 0 : i % 2 === 0 ? 1 : 0.2,
      ttft_p50_ms: 250,
      ttft_avg_ms: 260,
    }));

    const monitorData = createChannelMonitorResponse({
      range: '3h',
      ttft_metric_kind: 'percentile',
      models: [
        {
          model: 'gpt-5.4',
          requests: 100,
          success_count: 99,
          error_count: 1,
          success_rate: 0.99,
          error_rate: 0.01,
          ttft_p50_ms: 320,
          ttft_p90_ms: 640,
          ttft_avg_ms: 350,
          tokens_per_sec: 80,
          cache_rate: 0.5,
          cache_read_tokens: 5000,
          rpm: 12.4,
          timeline: denseSlots,
        },
        {
          model: 'gpt-5.3-zero-traffic',
          requests: 0,
          success_count: 0,
          error_count: 0,
          success_rate: 0,
          error_rate: 0,
          ttft_p50_ms: null,
          ttft_p90_ms: null,
          ttft_avg_ms: null,
          tokens_per_sec: 0,
          cache_rate: 0,
          cache_read_tokens: 0,
          rpm: 0,
          timeline: [],
        },
        {
          model: 'gpt-5.3-no-ttft',
          requests: 5,
          success_count: 2,
          error_count: 3,
          success_rate: 0.4,
          error_rate: 0.6,
          ttft_p50_ms: null,
          ttft_p90_ms: null,
          ttft_avg_ms: null,
          tokens_per_sec: 10,
          cache_rate: 0,
          cache_read_tokens: 0,
          rpm: 0.5,
          timeline: [denseSlots[1]],
        },
      ],
      errors: [
        { category: 'rate_limit', model: 'gpt-5.4', status_code: 429, count: 4, message: 'rate limited' },
        { category: 'rate_limit', model: 'gpt-5.3-no-ttft', status_code: 429, count: 6, message: 'rate limited' },
        { category: 'upstream_5xx', model: 'gpt-5.4', status_code: 502, count: 3, message: 'bad gateway' },
        { category: 'ignored_zero', model: 'gpt-5.4', status_code: 500, count: 0, message: 'ignored' },
      ],
    });

    const { rerender } = render(
      <PulseMatrix data={monitorData} error={new Error('poll timeout')} onRetry={onRetry} />,
    );

    // Stale banner visible & retry works
    expect(screen.getByText(/最新轮询失败，当前展示最近一次成功快照/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '立即重试' }));
    expect(onRetry).toHaveBeenCalledTimes(1);

    // Percentile header & values
    expect(screen.getByText('P50 / P90 TTFT')).toBeInTheDocument();
    expect(screen.getByText('320ms / 640ms')).toBeInTheDocument();
    expect(screen.getByText('暂无时段明细')).toBeInTheDocument();

    // Aggregated errors sorted descending (rate_limit: 10 > upstream_5xx: 3), zero count ignored
    expect(screen.getByText('rate_limit')).toBeInTheDocument();
    expect(screen.getByText('10')).toBeInTheDocument();
    expect(screen.getByText('upstream_5xx')).toBeInTheDocument();
    expect(screen.queryByText('ignored_zero')).not.toBeInTheDocument();
    const rateLimitBadge = screen.getByText('rate_limit').closest('span[title]')!;
    expect(rateLimitBadge.getAttribute('title')).toContain('gpt-5.4 (429): 4');
    expect(rateLimitBadge.getAttribute('title')).toContain('gpt-5.3-no-ttft (429): 6');

    // Row click toggles model selection
    fireEvent.click(screen.getByText('gpt-5.4'));
    fireEvent.click(screen.getByText('gpt-5.4'));

    // Click empty slot (first slot has empty ts -> '未知时段 · 无流量')
    const firstSlotBtn = screen.getByRole('button', { name: /gpt-5\.4 未知时段 · 无流量/ });
    fireEvent.click(firstSlotBtn);
    expect(screen.getByText(/未知时段 · 无流量/)).toBeInTheDocument();
    // Clicking same slot again toggles off
    fireEvent.click(firstSlotBtn);
    expect(screen.queryByRole('button', { name: '收起' })).not.toBeInTheDocument();

    // Focus active slot shows detail banner & 收起 button closes it
    const activeSlotBtn = screen.getAllByRole('button', { name: /gpt-5\.4.*请求 10/ })[0];
    fireEvent.focus(activeSlotBtn);
    expect(screen.getByRole('button', { name: '收起' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '收起' }));
    expect(screen.queryByRole('button', { name: '收起' })).not.toBeInTheDocument();

    // 3d / avg TTFT mode renders '平均 TTFT' and avg fallback
    rerender(
      <PulseMatrix
        data={createChannelMonitorResponse({
          range: '3d',
          ttft_metric_kind: 'avg',
          models: [
            {
              ...monitorData.models[0],
              ttft_avg_ms: null,
              ttft_p50_ms: 410,
            },
          ],
          errors: [],
        })}
      />,
    );
    expect(screen.getByText('平均 TTFT')).toBeInTheDocument();
    expect(screen.getByText('410ms')).toBeInTheDocument();
  });
});

describe('QuotaBar: unlimited, blocked, 0%, normal, warning, critical, overdrawn & compact', () => {
  it('renders unlimited, blocked, tiny used, green/amber/red thresholds & overdrawn >100%', () => {
    const { rerender } = render(<QuotaBar label="1D" used={0} limit={null} />);
    let bar = screen.getByRole('progressbar', { name: '1D 额度使用进度' });
    expect(bar).not.toHaveAttribute('aria-valuenow');
    expect(bar).toHaveAttribute('aria-valuetext', '$0.00 / 不限额');
    expect(screen.getByText(/∞/)).toBeInTheDocument();

    // Blocked ($0 limit) + NaN used
    rerender(<QuotaBar label="7D" used={Number.NaN} limit={0} compact />);
    bar = screen.getByRole('progressbar', { name: '7D 额度使用进度' });
    expect(bar).toHaveAttribute('aria-valuenow', '100');
    expect(bar).toHaveAttribute('aria-valuetext', '$0.00 / $0（已封禁）');
    expect(screen.getByText(/\$0（已封禁）/)).toBeInTheDocument();

    // Tiny positive used (<$0.01) & green normal (<80%)
    rerender(<QuotaBar label="1D" used={0.003} limit={100} />);
    bar = screen.getByRole('progressbar', { name: '1D 额度使用进度' });
    expect(bar).toHaveAttribute('aria-valuenow', '0');
    expect(bar).toHaveAttribute('aria-valuetext', '<$0.01 / $100.00 (0%)');
    expect(bar.firstElementChild?.className).toContain('--sem-green');

    // Warning (80%..94%)
    rerender(<QuotaBar label="1D" used={85} limit={100} />);
    bar = screen.getByRole('progressbar', { name: '1D 额度使用进度' });
    expect(bar).toHaveAttribute('aria-valuenow', '85');
    expect(bar.firstElementChild?.className).toContain('--sem-amber');

    // Critical (95%..100%)
    rerender(<QuotaBar label="1D" used={96} limit={100} />);
    bar = screen.getByRole('progressbar', { name: '1D 额度使用进度' });
    expect(bar).toHaveAttribute('aria-valuenow', '96');
    expect(bar.firstElementChild?.className).toContain('--sem-red');
    expect(screen.queryByText('(96%)')).not.toBeInTheDocument();

    // Overdrawn (>100%)
    rerender(<QuotaBar label="1D" used={150} limit={100} />);
    bar = screen.getByRole('progressbar', { name: '1D 额度使用进度' });
    expect(bar).toHaveAttribute('aria-valuenow', '100');
    expect(bar).toHaveAttribute('aria-valuetext', '$150.00 / $100.00 (150% 超额)');
    expect(screen.getByText('(150%)')).toBeInTheDocument();
  });
});

describe('AccountStatusBadge: all status enums in zh-CN & en-US plus unknown fallback', () => {
  const cases: Array<[string, string, string]> = [
    ['active', '正常', 'Active'],
    ['normal', '正常', 'Active'],
    ['quota_paused', '配额暂停', 'Quota Paused'],
    ['temp_unschedulable', '临时冷却', 'Cooling'],
    ['rate_limited', '限流中', 'Rate Limited'],
    ['overloaded', '过载冷却', 'Overloaded'],
    ['error', '异常', 'Error'],
    ['disabled', '已停用', 'Disabled'],
    ['paused', '已停用', 'Disabled'],
    ['schedulable_off', '暂停调度', 'Unschedulable'],
    ['inactive_or_expired', '已停用', 'Disabled'],
  ];

  it('renders every known status accurately in zh-CN and en-US (case/whitespace insensitive)', () => {
    for (const [status, zh, en] of cases) {
      const rZh = renderWithProviders(<AccountStatusBadge status={` ${status.toUpperCase()} `} />, {
        locale: 'zh-CN',
      });
      expect(rZh.container.textContent).toBe(zh);
      rZh.unmount();

      const rEn = renderWithProviders(<AccountStatusBadge status={status} />, {
        locale: 'en-US',
      });
      expect(rEn.container.textContent).toBe(en);
      rEn.unmount();
    }
  });

  it('renders safe fallback for unknown, null, undefined & blank status without faking disabled (R2-175)', () => {
    const r1 = renderWithProviders(<AccountStatusBadge status="custom_probe_state" />);
    expect(screen.getByText('custom_probe_state')).toBeInTheDocument();
    expect(screen.getByTitle('未知运行状态: custom_probe_state')).toBeInTheDocument();
    r1.unmount();

    const r2 = renderWithProviders(<AccountStatusBadge status={null} />);
    expect(screen.getByText('未知状态')).toBeInTheDocument();
    expect(screen.getByTitle('未知运行状态: 未知状态')).toBeInTheDocument();
    r2.unmount();

    renderWithProviders(<AccountStatusBadge status="   " />);
    expect(screen.getByText('未知状态')).toBeInTheDocument();
  });
});

describe('Switch, KpiCard, EmptyState, PageSkeleton & RelativeTime', () => {
  it('toggles Switch and respects disabled state & ARIA attributes', () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <Switch checked={false} onChange={onChange} ariaLabel="启用加速" />,
    );
    const sw = screen.getByRole('switch', { name: '启用加速' });
    expect(sw).toHaveAttribute('aria-checked', 'false');
    fireEvent.click(sw);
    expect(onChange).toHaveBeenCalledWith(true);

    rerender(<Switch checked onChange={onChange} ariaLabel="启用加速" />);
    expect(sw).toHaveAttribute('aria-checked', 'true');
    fireEvent.click(sw);
    expect(onChange).toHaveBeenCalledWith(false);

    rerender(<Switch checked onChange={onChange} disabled ariaLabel="启用加速" />);
    expect(sw).toBeDisabled();
    fireEvent.click(sw);
    expect(onChange).toHaveBeenCalledTimes(2);
  });

  it('renders KpiCard across all accents, optional fields & long value compact sizing', () => {
    const accents = ['blue', 'green', 'amber', 'red', 'gray'] as const;
    for (const accent of accents) {
      const { unmount } = render(
        <KpiCard
          label={`指标-${accent}`}
          value="99.9%"
          unit="成功率"
          subtext="过去 24 小时"
          icon={<span data-testid="kpi-icon">*</span>}
          accent={accent}
        />,
      );
      expect(screen.getByText(`指标-${accent}`)).toBeInTheDocument();
      expect(screen.getByText('99.9%')).toBeInTheDocument();
      expect(screen.getByText('成功率')).toBeInTheDocument();
      expect(screen.getByText('过去 24 小时')).toBeInTheDocument();
      expect(screen.getByTestId('kpi-icon')).toBeInTheDocument();
      unmount();
    }

    // Long value >= 14 chars switches to compact font size & works without unit/subtext/icon
    render(<KpiCard label="超长数值" value="$123,456,789.00" />);
    const valEl = screen.getByText('$123,456,789.00');
    expect(valEl.className).toContain('text-[18px]');
  });

  it('renders EmptyState with and without action button', () => {
    const onClick = vi.fn();
    const { rerender } = render(
      <EmptyState
        icon={<span data-testid="empty-ic">!</span>}
        title="暂无密钥"
        description="点击下方按钮创建您的首个 API Key"
        action={
          <button type="button" onClick={onClick}>
            创建 Key
          </button>
        }
      />,
    );
    expect(screen.getByRole('status')).toBeInTheDocument();
    expect(screen.getByText('暂无密钥')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '创建 Key' }));
    expect(onClick).toHaveBeenCalledTimes(1);

    rerender(
      <EmptyState icon={<span>!</span>} title="空列表" description="无数据" />,
    );
    expect(screen.queryByRole('button')).not.toBeInTheDocument();
  });

  it('renders PageSkeleton variants (auth/dashboard/table/form/zero) and TableRowsSkeleton', () => {
    const { rerender, container } = render(<PageSkeleton variant="auth" />);
    expect(container.querySelector('[aria-label="正在加载页面"]')).toHaveAttribute('aria-busy', 'true');

    rerender(<PageSkeleton variant="dashboard" cards={3} rows={2} />);
    expect(container.querySelector('[aria-label="正在加载内容"]')).toHaveAttribute('aria-busy', 'true');
    expect(container.querySelectorAll('.g-card')).toHaveLength(4); // 3 cards + 1 rows card

    rerender(<PageSkeleton variant="table" rows={5} />);
    expect(container.querySelectorAll('.g-card')).toHaveLength(1);

    rerender(<PageSkeleton variant="form" rows={0} />);
    expect(container.querySelectorAll('.g-card')).toHaveLength(0);

    const { container: tableContainer } = render(
      <table>
        <tbody>
          <TableRowsSkeleton cols={4} rows={3} />
        </tbody>
      </table>,
    );
    expect(tableContainer.querySelectorAll('tr')).toHaveLength(3);
    expect(tableContainer.querySelectorAll('td')).toHaveLength(12);
  });

  it('renders RelativeTime for empty, valid & updating timestamps and invalid dates', () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-06-01T12:00:00.000Z'));

    const { rerender } = render(<RelativeTime iso={null} className="muted" />);
    expect(screen.getByText('—')).toHaveClass('muted');

    rerender(<RelativeTime iso="" />);
    expect(screen.getByText('—')).toBeInTheDocument();

    const iso = '2026-06-01T11:59:55.000Z';
    rerender(<RelativeTime iso={iso} className="ts-cls" />);
    const timeEl = screen.getByText('刚刚');
    expect(timeEl.tagName).toBe('TIME');
    expect(timeEl).toHaveAttribute('datetime', iso);
    expect(timeEl.getAttribute('title')).toMatch(/2026/);

    // Advance system clock 2 minutes and re-render -> updates to 2 分钟前
    vi.advanceTimersByTime(120_000);
    rerender(<RelativeTime iso={iso} className="ts-cls" />);
    expect(screen.getByText('2 分钟前')).toBeInTheDocument();

    // Invalid date string renders raw safely
    rerender(<RelativeTime iso="bad-ts" />);
    expect(screen.getByText('bad-ts').tagName).toBe('TIME');
  });

  it('auto-ticks future timestamps within 24h across tiers, stops after expiry, skips >=24h, and cleans up on unmount', () => {
    vi.useFakeTimers();
    const baseMs = Date.parse('2026-06-01T12:00:00.000Z');
    vi.setSystemTime(baseMs);

    // 1. Short-window future timestamp (<60s): ticks every 1s and stops once expired
    const shortIso = new Date(baseMs + 12_000).toISOString();
    const { rerender, unmount } = render(<RelativeTime iso={shortIso} />);
    expect(screen.getByText('12 秒后')).toBeInTheDocument();

    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    expect(screen.getByText('11 秒后')).toBeInTheDocument();

    // Advance 2 more seconds to cross into '即将' (<10s)
    act(() => {
      vi.advanceTimersByTime(2_000);
    });
    expect(screen.getByText('即将')).toBeInTheDocument();

    // Advance past target timestamp -> stops scheduling further timers
    act(() => {
      vi.advanceTimersByTime(15_000);
    });
    expect(vi.getTimerCount()).toBe(0);

    // 2. Medium-window future timestamp (<1h): 15s tick tier
    const medIso = new Date(Date.now() + 2 * 60_000).toISOString();
    rerender(<RelativeTime iso={medIso} />);
    expect(screen.getByText('2 分钟后')).toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(1);
    act(() => {
      vi.advanceTimersByTime(15_000);
    });
    expect(vi.getTimerCount()).toBe(1);

    // 3. Long-window future timestamp (<24h): 60s tick tier
    const longIso = new Date(Date.now() + 2 * 3_600_000).toISOString();
    rerender(<RelativeTime iso={longIso} />);
    expect(screen.getByText('2 小时后')).toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(1);
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(vi.getTimerCount()).toBe(1);

    // 4. >=24h future timestamp: no active timer created
    const farIso = new Date(Date.now() + 26 * 3_600_000).toISOString();
    rerender(<RelativeTime iso={farIso} />);
    expect(screen.getByText('1 天后')).toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(0);

    // 5. Re-arm <60s timer and unmount -> clears pending timeout cleanly
    const unmountIso = new Date(Date.now() + 30_000).toISOString();
    rerender(<RelativeTime iso={unmountIso} />);
    expect(vi.getTimerCount()).toBe(1);
    unmount();
    expect(vi.getTimerCount()).toBe(0);

    // 6. futureOnly: crossing 0 switches cleanly to expiredText (never past-tense '刚刚' / '秒前')
    const now2 = Date.parse('2026-06-01T13:00:00.000Z');
    vi.setSystemTime(now2);
    const coolIso = new Date(now2 + 2_500).toISOString();
    const view2 = render(<RelativeTime iso={coolIso} futureOnly />);
    expect(screen.getByText('即将')).toBeInTheDocument();
    act(() => {
      vi.advanceTimersByTime(2_600);
    });
    expect(screen.getByText('即将恢复')).toBeInTheDocument();
    expect(screen.queryByText(/刚刚|秒前/)).not.toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(0);

    // Already-expired futureOnly timestamp with custom expiredText renders without past tense or timer
    view2.rerender(
      <RelativeTime iso={new Date(now2 - 120_000).toISOString()} futureOnly expiredText="已到期" />,
    );
    expect(screen.getByText('已到期')).toBeInTheDocument();
    expect(screen.queryByText(/分钟前|刚刚/)).not.toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(0);
    view2.unmount();
  });

  it('asserts terminal DOM text for RelativeTime(futureOnly) across +1s -> 0 -> -1s -> -60s timeline without past tense', () => {
    vi.useFakeTimers();
    const baseMs = Date.parse('2026-06-01T14:00:00.000Z');
    vi.setSystemTime(baseMs);
    const targetIso = new Date(baseMs + 1_000).toISOString();

    const { container, rerender, unmount } = render(<RelativeTime iso={targetIso} futureOnly />);
    const timeEl = () => container.querySelector('time')!;

    // +1s before target
    expect(timeEl().textContent).toBe('即将');
    expect(timeEl().textContent).not.toMatch(/刚刚|秒前|分钟前/);

    // 0s exact boundary
    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    expect(timeEl().textContent).toBe('即将恢复');
    expect(timeEl().textContent).not.toMatch(/刚刚|秒前|分钟前/);
    expect(vi.getTimerCount()).toBe(0);

    // -1s past target
    vi.setSystemTime(baseMs + 2_000);
    rerender(<RelativeTime iso={targetIso} futureOnly />);
    expect(timeEl().textContent).toBe('即将恢复');
    expect(timeEl().textContent).not.toMatch(/刚刚|秒前|分钟前/);

    // -60s past target
    vi.setSystemTime(baseMs + 61_000);
    rerender(<RelativeTime iso={targetIso} futureOnly />);
    expect(timeEl().textContent).toBe('即将恢复');
    expect(timeEl().textContent).not.toMatch(/刚刚|秒前|分钟前/);
    expect(vi.getTimerCount()).toBe(0);

    unmount();
  });

  it('resets selectedSlot when range changes and syncs/clears selectedSlot on observed_at refresh (FE-12)', () => {
    const baseData = createChannelMonitorResponse({
      range: '3h',
      observed_at: '2026-04-01T12:00:00.000Z',
    });
    const { rerender } = render(<PulseMatrix data={baseData} />);

    // Select a timeline slot -> detail bar appears showing requests=45
    const slotBtn = screen.getByRole('button', { name: /gpt-5\.3-codex .*请求 45/ });
    fireEvent.click(slotBtn);
    expect(screen.getByRole('status')).toHaveTextContent('请求 45，失败 0');

    // Same range with new observed_at updates slot metrics in place
    const updatedSameRange = createChannelMonitorResponse({
      range: '3h',
      observed_at: '2026-04-01T12:00:30.000Z',
      models: [
        {
          ...baseData.models[0],
          timeline: baseData.models[0].timeline.map((s, idx) =>
            idx === 0 ? { ...s, requests: 99, errors: 1, success_rate: 0.99 } : s,
          ),
        },
      ],
    });
    rerender(<PulseMatrix data={updatedSameRange} />);
    expect(screen.getByRole('status')).toHaveTextContent('请求 99，失败 1');

    // When selected slot rolls out of timeline window on next poll, selectedSlot clears
    const rolledOutData = createChannelMonitorResponse({
      range: '3h',
      observed_at: '2026-04-01T12:05:00.000Z',
      models: [
        {
          ...baseData.models[0],
          timeline: [{ ...baseData.models[0].timeline[0], ts: '2026-04-01T12:05:00.000Z' }],
        },
      ],
    });
    rerender(<PulseMatrix data={rolledOutData} />);
    expect(screen.queryByRole('status')).not.toBeInTheDocument();

    // Select new slot, then switch range 3h -> 3d -> selectedSlot resets immediately
    fireEvent.click(screen.getByRole('button', { name: /gpt-5\.3-codex/ }));
    expect(screen.getByRole('status')).toBeInTheDocument();

    rerender(
      <PulseMatrix
        data={createChannelMonitorResponse({
          range: '3d',
          observed_at: '2026-04-01T12:05:00.000Z',
        })}
      />,
    );
    expect(screen.queryByRole('status')).not.toBeInTheDocument();
  });
});
