import { act, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MemberUsageErrorsPage } from '../../../pages/MemberUsageErrorsPage';
import {
  apiErrorResponse,
  createApiKeyItem,
  createErrorLogItem,
  createUsageLogItem,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.unstubAllGlobals();
  window.history.replaceState(null, '', '/');
});

describe('MemberUsageErrorsPage', () => {
  it('reads initial URL query params, shares filters across tabs, preserves ghost options, and syncs URL', async () => {
    const key1 = createApiKeyItem({ id: 300, name: 'laptop-key', masked_key: 'sk-lap…300' });
    const key2 = createApiKeyItem({ id: 301, name: 'deleted-soon', masked_key: 'sk-del…301' });
    const log1 = createUsageLogItem({
      id: 'u-1',
      api_key_id: 300,
      api_key_name: 'laptop-key',
      model: 'gpt-5.4',
      endpoint: '/v1/responses',
      stream: true,
      actual_cost: '0.025',
    });
    const log2 = createUsageLogItem({
      id: 'u-2',
      api_key_id: 999,
      api_key_name: null,
      model: '',
      endpoint: '',
      stream: false,
      actual_cost: '0.01',
    });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [key1, key2] }));
    router.get('/api/v1/me/usage', () =>
      jsonResponse({
        items: [log1, log2],
        total: 2,
        filter_options: {
          models: ['gpt-5.3-codex', 'gpt-5.4'],
          endpoints: ['/v1/responses', '/v1/chat/completions'],
        },
      }),
    );
    router.get('/api/v1/me/errors', () =>
      jsonResponse({
        items: [
          createErrorLogItem({
            id: 'me-e-1',
            status_code: 429,
            category: 'rate_limit',
            model: 'gpt-5.4',
            endpoint: '/v1/chat/completions',
            message: 'Too many requests',
            duration_ms: 410,
          }),
        ],
        total: 3,
      }),
    );

    const { user, queryClient } = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-usage-1',
      initialPath: '/usage?range=all&page=1',
    });

    expect(await screen.findByText('laptop-key')).toBeInTheDocument();
    const table = screen.getByRole('table', { name: '个人调用明细' });
    expect(within(table).getByText('#999')).toBeInTheDocument();
    expect(within(table).getByText('流式')).toBeInTheDocument();
    expect(within(table).getByText('非流式')).toBeInTheDocument();

    // Live tab badges & quick jump pill reflect both usage & error totals
    const usageTab = screen.getByRole('tab', { name: /调用明细/ });
    const errTab = screen.getByRole('tab', { name: /错误诊断/ });
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    expect(usageTab).toHaveTextContent('2');
    expect(errTab).toHaveTextContent('3');
    expect(screen.getByRole('button', { name: /查看 3 条错误诊断/ })).toBeInTheDocument();

    // Verify range=all is explicitly passed in initial request for both usage and errors
    const firstCall = router.lastCall('/api/v1/me/usage', 'GET');
    expect(firstCall?.searchParams.get('range')).toBe('all');
    expect(firstCall?.searchParams.get('page')).toBe('1');
    expect(firstCall?.searchParams.get('page_size')).toBe('30');
    const firstErrCall = router.lastCall('/api/v1/me/errors', 'GET');
    expect(firstErrCall?.searchParams.get('range')).toBe('all');

    // Select filters: apiKey=301, model=gpt-5.4, endpoint=/v1/chat/completions, stream=false
    const apiKeySelect = screen.getByLabelText('API 密钥') as HTMLSelectElement;
    const modelSelect = screen.getByLabelText('模型') as HTMLSelectElement;
    const endpointSelect = screen.getByLabelText('端点') as HTMLSelectElement;
    const streamSelect = screen.getByLabelText('请求类型') as HTMLSelectElement;
    const rangeSelect = screen.getByLabelText('时间范围') as HTMLSelectElement;

    await user.selectOptions(apiKeySelect, '301');
    await user.selectOptions(modelSelect, 'gpt-5.4');
    await user.selectOptions(endpointSelect, '/v1/chat/completions');
    await user.selectOptions(streamSelect, 'false');

    await waitFor(() => {
      const last = router.lastCall('/api/v1/me/usage', 'GET');
      expect(last?.searchParams.get('api_key_id')).toBe('301');
      expect(last?.searchParams.get('model')).toBe('gpt-5.4');
      expect(last?.searchParams.get('endpoint')).toBe('/v1/chat/completions');
      expect(last?.searchParams.get('stream')).toBe('false');
      expect(last?.searchParams.get('range')).toBe('all');

      const lastErr = router.lastCall('/api/v1/me/errors', 'GET');
      expect(lastErr?.searchParams.get('api_key_id')).toBe('301');
      expect(lastErr?.searchParams.get('model')).toBe('gpt-5.4');
      expect(lastErr?.searchParams.get('endpoint')).toBe('/v1/chat/completions');
      expect(lastErr?.searchParams.get('range')).toBe('all');
    });

    // Click quick-jump pill to errors tab -> hides stream select, keeps 4 shared filters, shows duration & details
    await user.click(screen.getByRole('button', { name: /查看 3 条错误诊断/ }));
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(screen.queryByLabelText('请求类型')).not.toBeInTheDocument();
    expect(await screen.findByText('Too many requests')).toBeInTheDocument();
    expect(screen.getByText('410ms')).toBeInTheDocument();

    // Switch back to usage tab
    await user.click(usageTab);

    // Narrow backend filter_options AND remove key 301 -> ghost values MUST remain visible and selected!
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [key1] }));
    router.get('/api/v1/me/usage', () =>
      jsonResponse({
        items: [],
        total: 0,
        filter_options: {
          models: ['gpt-5.3-codex'],
          endpoints: ['/v1/responses'],
        },
      }),
    );

    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-keys'] });
      await queryClient.invalidateQueries({ queryKey: ['member-usage'] });
    });

    expect(await screen.findByText('未找到匹配的调用记录')).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '已删除或不在列表中的密钥 (#301)' })).toBeInTheDocument();
    expect(apiKeySelect.value).toBe('301');
    expect(screen.getByRole('option', { name: 'gpt-5.4' })).toBeInTheDocument();
    expect(modelSelect.value).toBe('gpt-5.4');
    expect(screen.getByRole('option', { name: '/v1/chat/completions' })).toBeInTheDocument();
    expect(endpointSelect.value).toBe('/v1/chat/completions');

    // Change range to 24h -> URL syncs ?range=24h
    await user.selectOptions(rangeSelect, '24h');
    await waitFor(() => expect(window.location.search).toBe('?range=24h'));

    // Click header refresh and toolbar refresh-all
    const beforeRefresh = router.callsFor('/api/v1/me/usage', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() =>
      expect(router.callsFor('/api/v1/me/usage', 'GET').length).toBeGreaterThan(beforeRefresh),
    );
    await user.click(screen.getByRole('button', { name: '刷新全部' }));

    // Click reset -> restores default range=7d and clears URL query
    await user.click(screen.getByRole('button', { name: '重置' }));
    await waitFor(() => {
      expect(apiKeySelect.value).toBe('');
      expect(modelSelect.value).toBe('');
      expect(endpointSelect.value).toBe('');
      expect((screen.getByLabelText('请求类型') as HTMLSelectElement).value).toBe('all');
      expect(rangeSelect.value).toBe('7d');
      expect(window.location.search).toBe('');
    });
  });

  it('paginates usage logs, clamps out-of-range page when total shrinks (R2-091), and recovers from API error', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/me/errors', () => jsonResponse({ items: [], total: 0 }));
    router.once('GET', '/api/v1/me/usage', () =>
      apiErrorResponse(500, 'USAGE_ERR', '查询调用明细失败'),
    );

    const { user, queryClient } = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-usage-pg',
    });

    expect(await screen.findByText(/加载调用明细失败：查询调用明细失败/)).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: /调用明细/ })).toHaveTextContent('!');

    // Retry returns 45 total items (2 pages)
    router.get('/api/v1/me/usage', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [createUsageLogItem({ id: `p${p}-item`, model: `model-page-${p}` })],
        total: 45,
      });
    });

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('model-page-1')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 45 条）')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /上一页/ })).toBeDisabled();

    // Go to page 2 -> URL includes page=2
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('model-page-2')).toBeInTheDocument();
    expect(window.location.search).toBe('?page=2');
    expect(screen.getByRole('button', { name: /下一页/ })).toBeDisabled();

    // Back to page 1 and forward to page 2 again
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(await screen.findByText('model-page-1')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('model-page-2')).toBeInTheDocument();

    // Now total shrinks to 5 (totalPages=1) -> R2-091 auto-clamps page back to 1
    router.get('/api/v1/me/usage', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: p === 1 ? [createUsageLogItem({ id: 'clamped-1', model: 'clamped-model' })] : [],
        total: 5,
      });
    });
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-usage'] });
    });

    expect(await screen.findByText('clamped-model')).toBeInTheDocument();
    // Auto-clamp updates UI state back to page 1 without reverse history.replaceState in useEffect
    expect(router.lastCall('/api/v1/me/usage', 'GET')?.searchParams.get('page')).toBe('1');
    expect(window.location.search).toBe('?page=2');
  });

  it('switches to errors tab (including via URL query), paginates, auto-clamps error page, and handles error/empty/retry states', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/me/usage', () => jsonResponse({ items: [], total: 0 }));
    router.once('GET', '/api/v1/me/errors', () =>
      apiErrorResponse(503, 'ERR_LIST_DOWN', '诊断服务暂不可用'),
    );

    const { user, queryClient } = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-errs',
      initialPath: '/usage?tab=errors&range=invalid&page=0',
    });

    expect(await screen.findByText(/加载错误记录失败：诊断服务暂不可用/)).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: /错误诊断/ })).toHaveTextContent('!');

    // Retry returns 40 error items (2 pages)
    router.get('/api/v1/me/errors', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [
          createErrorLogItem({
            id: `e-${p}`,
            status_code: p === 1 ? 429 : 502,
            category: p === 1 ? 'rate_limit' : '',
            model: p === 1 ? 'gpt-5.3-codex' : '',
            endpoint: p === 1 ? '/v1/responses' : '',
            message: `Error message page ${p}`,
          }),
        ],
        total: 40,
      });
    });

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('Error message page 1')).toBeInTheDocument();
    expect(screen.getByText('429 · 速率或并发限流')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 40 条）')).toBeInTheDocument();

    // Open error diagnostic modal and verify safe details + copy report
    await user.click(screen.getByRole('button', { name: /查看错误 .* 详情/ }));
    const errDlg = await screen.findByRole('dialog', { name: '异常诊断详情' });
    expect(within(errDlg).getByText('归因解读与排查建议')).toBeInTheDocument();
    expect(within(errDlg).getByText('Error message page 1')).toBeInTheDocument();
    await user.click(within(errDlg).getAllByRole('button', { name: '关闭' })[0]);

    // Go to error page 2
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('Error message page 2')).toBeInTheDocument();
    expect(screen.getByText('502 · 速率或并发限流')).toBeInTheDocument();

    // Manual refresh button
    const beforeRefresh = router.callsFor('/api/v1/me/errors', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() =>
      expect(router.callsFor('/api/v1/me/errors', 'GET').length).toBeGreaterThan(beforeRefresh),
    );

    // Go back to page 1 and forward to page 2
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(await screen.findByText('Error message page 1')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('Error message page 2')).toBeInTheDocument();

    // Total drops to 0 -> auto-clamps errPage to 1 and displays empty state
    router.get('/api/v1/me/errors', () => jsonResponse({ items: [], total: 0 }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-errors'] });
    });
    expect(await screen.findByText('无错误记录')).toBeInTheDocument();

    // Switch back to usage tab and back to errors tab
    await user.click(screen.getByRole('tab', { name: /调用明细/ }));
    expect(await screen.findByText('未找到匹配的调用记录')).toBeInTheDocument();
    await user.click(screen.getByRole('tab', { name: /错误诊断/ }));
    expect(await screen.findByText('无错误记录')).toBeInTheDocument();
  });

  it('handles missing optional fields, omitted items/keys arrays, loading badges, and non-Error fetch rejections', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({}));
    router.get('/api/v1/me/usage', () =>
      jsonResponse({
        items: [
          {
            id: 'u-sparse',
            request_id: 'r-sparse',
            user_id: 2,
            user_email: 'a@example.com',
            username: 'A',
            team_id: 10,
            api_key_id: null,
            api_key_name: null,
            account_id: 1,
            account_name: 'a',
            group_id: 1,
            group_name: 'g',
            model: '',
            endpoint: '',
            stream: false,
            input_tokens: undefined,
            output_tokens: undefined,
            cache_read_tokens: undefined,
            total_tokens: 0,
            actual_cost: undefined,
            duration_ms: null,
            first_token_ms: null,
            created_at: '2026-04-01T08:00:00.000Z',
          },
        ],
      }),
    );
    router.get('/api/v1/me/errors', () =>
      jsonResponse({
        items: [
          {
            ...createErrorLogItem({ id: 'e-empty-msg', message: '' }),
            status_code: undefined as unknown as number,
          },
        ],
      }),
    );

    const { user, unmount } = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-sparse',
    });
    expect(await screen.findByText('$0.0000')).toBeInTheDocument();

    await user.click(screen.getByRole('tab', { name: /错误诊断/ }));
    expect(await screen.findByText('— · 速率或并发限流')).toBeInTheDocument();

    // Omitted items on usage & errors
    router.get('/api/v1/me/usage', () => jsonResponse({ total: 0 }));
    router.get('/api/v1/me/errors', () => jsonResponse({ total: 0 }));
    await user.click(screen.getByRole('button', { name: '刷新全部' }));
    expect(await screen.findByText('无错误记录')).toBeInTheDocument();
    await user.click(screen.getByRole('tab', { name: /调用明细/ }));
    expect(await screen.findByText('未找到匹配的调用记录')).toBeInTheDocument();
    unmount();

    // Non-Error rejections on usage and errors
    router.get('/api/v1/me/usage', () => {
      throw 'raw-usage-fail';
    });
    router.get('/api/v1/me/errors', () => {
      throw 'raw-errors-fail';
    });
    const v2 = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-nonerr',
      initialPath: '/usage',
    });
    expect(await v2.findByText(/加载调用明细失败：请重试/)).toBeInTheDocument();
    expect(v2.getByRole('button', { name: /查看错误诊断异常/ })).toBeInTheDocument();
    await v2.user.click(v2.getByRole('button', { name: /查看错误诊断异常/ }));
    expect(await v2.findByText(/加载错误记录失败：请重试/)).toBeInTheDocument();
  });

  it('FE-14: preserves shared range on errors tab, supports WAI-ARIA keyboard navigation and browser popstate', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/me/usage', () => jsonResponse({ items: [], total: 0 }));
    router.get('/api/v1/me/errors', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [createErrorLogItem({ id: `err-p-${p}`, message: `Err page ${p}` })],
        total: 60,
      });
    });

    const { user } = renderWithProviders(<MemberUsageErrorsPage />, {
      token: 'tok-fe14',
      initialPath: '/usage?tab=errors&range=30d&err_page=2',
    });

    // Starts on errors tab page 2, keeping shared range=30d in both request & URL
    expect(await screen.findByText('Err page 2')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/me/errors')?.searchParams.get('page')).toBe('2');
    expect(router.lastCall('/api/v1/me/errors')?.searchParams.get('range')).toBe('30d');
    expect(window.location.search).toBe('?tab=errors&range=30d&err_page=2');

    // Navigate back to error page 1 -> removes err_page=1 while keeping shared range=30d
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(await screen.findByText('Err page 1')).toBeInTheDocument();
    expect(window.location.search).toBe('?tab=errors&range=30d');

    // WAI-ARIA roving tabIndex & keyboard switching
    const usageTab = screen.getByRole('tab', { name: /调用明细/ });
    const errTab = screen.getByRole('tab', { name: /错误诊断/ });
    expect(errTab).toHaveAttribute('tabindex', '0');
    expect(errTab).toHaveAttribute('aria-controls', 'member-logs-panel-errors');
    expect(usageTab).toHaveAttribute('tabindex', '-1');
    expect(usageTab).not.toHaveAttribute('aria-controls');

    errTab.focus();
    await user.keyboard('{Home}');
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    expect(usageTab).toHaveFocus();
    await waitFor(() => expect(window.location.search).toBe('?range=30d'));

    await user.keyboard('{End}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(errTab).toHaveFocus();

    await user.keyboard('{ArrowLeft}');
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{ArrowRight}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{Escape}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');

    // Browser popstate syncs tab & range cleanly without rewriting unrelated query params
    window.history.replaceState(null, '', '/usage?range=24h&ext=keep');
    act(() => {
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => {
      expect(usageTab).toHaveAttribute('aria-selected', 'true');
      expect((screen.getByLabelText('时间范围') as HTMLSelectElement).value).toBe('24h');
    });
    expect(window.location.search).toBe('?range=24h&ext=keep');

    // Incremental URL update on user tab click preserves unrelated params like ext=keep
    await user.click(errTab);
    expect(window.location.search).toBe('?range=24h&ext=keep&tab=errors');
  });
});
