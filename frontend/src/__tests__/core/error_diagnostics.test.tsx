import { screen, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { ErrorDiagnosticModal } from '../../components/ErrorDiagnosticModal';
import { createErrorLogItem, renderWithProviders } from '../../test/testUtils';
import {
  buildDiagnosticReport,
  classifySlaBadge,
  DIAGNOSTIC_CATEGORY_OPTIONS,
  diagnosticToneBadgeClass,
  getErrorCategoryMeta,
  getErrorPhaseMeta,
  hasActiveTextSelection,
  resolveErrorCategoryCode,
  summarizeUserAgent,
} from '../../utils/errorDiagnostics';

describe('utils/errorDiagnostics', () => {
  it('resolves all canonical error categories, fallback buckets, phases, and status fallbacks', () => {
    expect(resolveErrorCategoryCode({ error_category: 'capacity_shed', category: 'upstream', status_code: 503 })).toBe(
      'capacity_shed',
    );
    expect(resolveErrorCategoryCode({ error_category: '', category: 'service_unavailable', status_code: 503 })).toBe(
      'service_unavailable',
    );
    expect(resolveErrorCategoryCode({ status_code: 499 })).toBe('client_cancelled');
    expect(resolveErrorCategoryCode({ status_code: 504 })).toBe('timeout');
    expect(resolveErrorCategoryCode({ status_code: 429 })).toBe('rate_limit');
    expect(resolveErrorCategoryCode({ status_code: 401 })).toBe('authentication');
    expect(resolveErrorCategoryCode({ status_code: 403 })).toBe('group_access');
    expect(resolveErrorCategoryCode({ status_code: 418 })).toBe('other');

    expect(getErrorCategoryMeta('account_pool_unavailable').label).toBe('号池暂无可用账号');
    expect(getErrorCategoryMeta('service_unavailable').label).toBe('通道暂不可用');
    expect(getErrorCategoryMeta('client_cancelled').tone).toBe('neutral');
    expect(getErrorCategoryMeta('', 499).code).toBe('client_cancelled');
    expect(getErrorCategoryMeta('', 504).code).toBe('timeout');
    expect(getErrorCategoryMeta('', 429).code).toBe('rate_limit');
    expect(getErrorCategoryMeta('', 503).code).toBe('service_unavailable');
    expect(getErrorCategoryMeta('', 502).code).toBe('upstream_5xx');
    expect(getErrorCategoryMeta('', 401).code).toBe('authentication');
    expect(getErrorCategoryMeta('', 403).code).toBe('group_access');
    expect(getErrorCategoryMeta('unknown_code', 500).label).toBe('其他异常');

    expect(getErrorPhaseMeta('client').label).toBe('客户端阶段');
    expect(getErrorPhaseMeta('routing').label).toBe('路由调度阶段');
    expect(getErrorPhaseMeta('upstream').label).toBe('上游执行阶段');
    expect(getErrorPhaseMeta('internal').label).toBe('网关内部阶段');
    expect(getErrorPhaseMeta('').label).toBe('未知阶段');
    expect(getErrorPhaseMeta('custom_stage').label).toBe('custom_stage');
  });

  it('classifies non-SLA rows accurately without mislabeling 499 client disconnects as failover hops', () => {
    expect(
      classifySlaBadge({
        count_in_sla: true,
        status_code: 503,
        error_category: 'account_pool_unavailable',
        error_phase: 'routing',
      }),
    ).toMatchObject({ shortLabel: '终端失败', tone: 'red' });

    expect(
      classifySlaBadge({
        count_in_sla: false,
        status_code: 499,
        error_category: 'client_cancelled',
        error_phase: 'client',
      }),
    ).toMatchObject({ shortLabel: '客户端中断（非 SLA）', tone: 'neutral' });

    expect(
      classifySlaBadge({
        count_in_sla: false,
        status_code: 429,
        error_category: 'rate_or_capacity',
        error_phase: 'client',
      }),
    ).toMatchObject({ shortLabel: '本地限流（非 SLA）', tone: 'amber' });

    expect(
      classifySlaBadge({
        count_in_sla: false,
        status_code: 400,
        error_category: 'invalid_request',
        error_phase: 'client',
      }),
    ).toMatchObject({ shortLabel: '客户端异常（非 SLA）', tone: 'neutral' });

    expect(
      classifySlaBadge({
        count_in_sla: false,
        status_code: 502,
        error_category: 'capacity_shed',
        error_phase: 'upstream',
      }),
    ).toMatchObject({ shortLabel: '自动重试跳（非 SLA）', tone: 'amber' });

    expect(diagnosticToneBadgeClass('red')).toContain('sem-red');
    expect(diagnosticToneBadgeClass('amber')).toContain('sem-amber');
    expect(diagnosticToneBadgeClass('neutral')).toContain('bg-surface-alt');
  });

  it('summarizes User-Agent strings and builds role-scoped diagnostic reports without leaking admin internals', () => {
    expect(summarizeUserAgent(null)).toBe('—');
    expect(summarizeUserAgent('codex_cli_rs/0.180.0 (macOS 15.3)')).toBe('Codex CLI 0.180.0');
    expect(summarizeUserAgent('codex app server/1.2.3')).toBe('Codex App 1.2.3');
    expect(summarizeUserAgent('OpenAI/Python 1.99.0')).toBe('OpenAI Python 1.99.0');
    expect(summarizeUserAgent('OpenAI/JS 4.100.0')).toBe('OpenAI JS 4.100.0');
    expect(summarizeUserAgent('a'.repeat(50))).toBe(`${'a'.repeat(36)}…`);
    expect(summarizeUserAgent('curl/8.7.1')).toBe('curl/8.7.1');

    const fullErr = createErrorLogItem({
      request_id: 'req_diag_01',
      user_id: 7,
      username: 'alice',
      user_email: 'alice@example.com',
      team_id: 2,
      team_name: 'Core Team',
      api_key_id: 12,
      api_key_name: 'codex-laptop',
      group_id: 3,
      group_name: 'Pro Pool',
      account_id: 99,
      account_name: 'secret-upstream-acc',
      proxy_id: 5,
      proxy_name: 'tokyo-res-1.2.3.4',
      status_code: 503,
      upstream_status_code: 529,
      error_phase: 'upstream',
      error_category: 'capacity_shed',
      user_safe_message: 'Upstream capacity is temporarily busy, please retry shortly',
      message: 'Upstream capacity is temporarily busy, please retry shortly',
      internal_message: 'raw secret upstream detail 10.0.0.5',
      client_ip: '203.0.113.10',
      user_agent: 'codex_cli_rs/0.180.0',
      cf_ray: 'ray-hkg-999',
      count_in_sla: false,
    });

    const memberReport = buildDiagnosticReport(fullErr, 'member');
    expect(memberReport).toContain('Request ID: req_diag_01');
    expect(memberReport).toContain('API 密钥: codex-laptop');
    expect(memberReport).toContain('路由分组: Pro Pool (#3)');
    expect(memberReport).toContain('来源 IP: 203.0.113.10');
    expect(memberReport).not.toContain('secret-upstream-acc');
    expect(memberReport).not.toContain('tokyo-res-1.2.3.4');
    expect(memberReport).not.toContain('raw secret upstream detail');
    expect(memberReport).not.toContain('ray-hkg-999');

    const teamReport = buildDiagnosticReport(fullErr, 'team');
    expect(teamReport).toContain('调用用户: alice · alice@example.com');
    expect(teamReport).not.toContain('203.0.113.10');
    expect(teamReport).not.toContain('secret-upstream-acc');
    expect(teamReport).not.toContain('raw secret upstream detail');

    const adminReport = buildDiagnosticReport(fullErr, 'admin');
    expect(adminReport).toContain('所属团队: Core Team (#2)');
    expect(adminReport).toContain('调度账号: secret-upstream-acc');
    expect(adminReport).toContain('出口代理: tokyo-res-1.2.3.4');
    expect(adminReport).toContain('CF-Ray: ray-hkg-999');
    expect(adminReport).toContain('内部诊断信息: raw secret upstream detail 10.0.0.5');
    expect(adminReport).toContain('用户侧脱敏文案: Upstream capacity is temporarily busy');

    // Minimal / fallback branches for report builder
    const sparseReport = buildDiagnosticReport(
      createErrorLogItem({
        request_id: '',
        user_id: 42,
        username: null,
        user_email: null,
        team_id: null,
        team_name: null,
        api_key_id: 9,
        api_key_name: null,
        group_id: null,
        group_name: 'SoloGroup',
        account_id: 17,
        account_name: null,
        proxy_id: null,
        proxy_name: null,
        model: null,
        endpoint: '',
        error_phase: '',
        error_category: '',
        category: '',
        upstream_status_code: null,
        internal_message: '',
        user_safe_message: '',
        message: '',
        cf_ray: null,
        client_ip: null,
        user_agent: null,
      }),
      'admin',
    );
    expect(sparseReport).toContain('API 密钥: #9');
    expect(sparseReport).toContain('路由分组: SoloGroup');
    expect(sparseReport).toContain('调用用户: #42');
    expect(sparseReport).toContain('调度账号: #17');
    expect(sparseReport).toContain('出口代理: 直连');
    expect(sparseReport).toContain('内部诊断信息: —');

    // Category options include canonical `other` & text selection guard works
    expect(DIAGNOSTIC_CATEGORY_OPTIONS.some((o) => o.value === 'other')).toBe(true);
    expect(hasActiveTextSelection()).toBe(false);
    const selSpy = vi
      .spyOn(window, 'getSelection')
      .mockReturnValue({ toString: () => 'selected text' } as unknown as Selection);
    expect(hasActiveTextSelection()).toBe(true);
    selSpy.mockRestore();

    // Missing status_code renders '—' safely in diagnostic report
    const missingStatusReport = buildDiagnosticReport(
      {
        ...createErrorLogItem({ error_category: 'other' }),
        status_code: undefined as unknown as number,
      },
      'member',
    );
    expect(missingStatusReport).toContain('HTTP 状态: — · 其他异常');
  });
});

describe('components/ErrorDiagnosticModal', () => {
  it('renders admin full diagnostic details and supports copying IDs, raw message, and full report', async () => {
    const onClose = vi.fn();
    const item = createErrorLogItem({
      request_id: 'req_modal_admin_1',
      username: 'zhangsan',
      user_email: 'zhangsan@example.com',
      team_id: 3,
      team_name: 'Platform',
      api_key_id: 11,
      api_key_name: 'work-mac',
      group_id: 4,
      group_name: 'Codex Pro',
      account_id: 21,
      account_name: '柏丁',
      proxy_id: 8,
      proxy_name: '筑波-43.249.240.80',
      status_code: 499,
      upstream_status_code: 200,
      error_phase: 'client',
      error_category: 'client_cancelled',
      user_safe_message: 'Client cancelled',
      internal_message: 'Client disconnected before SSE stream completed',
      client_ip: '198.51.100.42',
      user_agent: 'codex_cli_rs/0.180.0 (Darwin)',
      cf_ray: 'a72225c09adabc74-HKG',
      count_in_sla: false,
      duration_ms: 8020,
    });

    const { user } = renderWithProviders(
      <ErrorDiagnosticModal item={item} audience="admin" onClose={onClose} />,
    );
    const writeText = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue(undefined);

    const dlg = screen.getByRole('dialog', { name: '异常诊断详情' });
    expect(within(dlg).getByText('499 · 客户端主动中断')).toBeInTheDocument();
    expect(within(dlg).getByText('客户端中断（非 SLA）')).toBeInTheDocument();
    expect(within(dlg).getByText('上游 HTTP 200')).toBeInTheDocument();
    expect(within(dlg).getByText('柏丁')).toBeInTheDocument();
    expect(within(dlg).getByText('筑波-43.249.240.80')).toBeInTheDocument();
    expect(within(dlg).getByText('zhangsan')).toBeInTheDocument();
    expect(within(dlg).getByText('Platform')).toBeInTheDocument();
    expect(within(dlg).getByText('Codex CLI 0.180.0')).toBeInTheDocument();
    expect(within(dlg).getByText('Client disconnected before SSE stream completed')).toBeInTheDocument();
    expect(within(dlg).getByText('Client cancelled')).toBeInTheDocument();

    await user.click(within(dlg).getByTitle('复制 Request ID'));
    expect(writeText).toHaveBeenCalledWith('req_modal_admin_1');

    await user.click(within(dlg).getByTitle('复制 CF-Ray'));
    expect(writeText).toHaveBeenCalledWith('a72225c09adabc74-HKG');

    await user.click(within(dlg).getByRole('button', { name: /复制原文/ }));
    expect(writeText).toHaveBeenCalledWith('Client disconnected before SSE stream completed');

    await user.click(within(dlg).getByRole('button', { name: /复制诊断报告/ }));
    expect(writeText).toHaveBeenLastCalledWith(expect.stringContaining('=== APICloud 异常诊断报告 ==='));

    await user.click(within(dlg).getAllByRole('button', { name: '关闭' })[0]);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('hides upstream account/proxy/internal_message/cf_ray in member and team audiences and handles null item', async () => {
    const item = createErrorLogItem({
      request_id: 'req_safe_modal',
      username: 'member-a',
      user_email: 'member-a@example.com',
      api_key_name: 'dev-key',
      group_name: 'Default Pool',
      account_name: 'hidden-acc',
      proxy_name: 'hidden-proxy',
      cf_ray: 'hidden-ray',
      internal_message: 'hidden-internal-stack',
      message: 'Service temporarily unavailable',
      user_safe_message: 'Service temporarily unavailable',
      status_code: 503,
      error_phase: 'routing',
      error_category: 'account_pool_unavailable',
      client_ip: '203.0.113.77',
    });

    const vMember = renderWithProviders(
      <ErrorDiagnosticModal item={item} audience="member" onClose={vi.fn()} />,
    );
    expect(vMember.getByText('503 · 号池暂无可用账号')).toBeInTheDocument();
    expect(vMember.getByText('203.0.113.77')).toBeInTheDocument();
    expect(vMember.queryByText('hidden-acc')).not.toBeInTheDocument();
    expect(vMember.queryByText('hidden-proxy')).not.toBeInTheDocument();
    expect(vMember.queryByText('hidden-internal-stack')).not.toBeInTheDocument();
    expect(vMember.queryByText('hidden-ray')).not.toBeInTheDocument();
    vMember.unmount();

    const vTeam = renderWithProviders(
      <ErrorDiagnosticModal item={item} audience="team" onClose={vi.fn()} />,
    );
    expect(vTeam.getByText('member-a')).toBeInTheDocument();
    expect(vTeam.queryByText('203.0.113.77')).not.toBeInTheDocument();
    expect(vTeam.queryByText('hidden-acc')).not.toBeInTheDocument();
    expect(vTeam.queryByText('hidden-internal-stack')).not.toBeInTheDocument();
    vTeam.unmount();

    const vClosed = renderWithProviders(
      <ErrorDiagnosticModal item={null} audience="member" onClose={vi.fn()} />,
    );
    expect(vClosed.queryByRole('dialog')).not.toBeInTheDocument();
  });
});
