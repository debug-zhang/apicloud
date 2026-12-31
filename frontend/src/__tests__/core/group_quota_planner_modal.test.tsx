import { fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { GroupQuotaPlannerModal } from '../../components/GroupQuotaPlannerModal';
import type { GroupQuotaRecommendationResponse } from '../../types';
import {
  apiErrorResponse,
  createGroupItem,
  installFetchMock,
  renderWithProviders,
} from '../../test/testUtils';

function createRecommendationResponse(
  overrides: Partial<GroupQuotaRecommendationResponse> = {},
): GroupQuotaRecommendationResponse {
  return {
    group: {
      id: 7,
      name: 'Codex-Pro',
      status: 'active',
      rate_multiplier: '1.0000',
      peak_rate_enabled: false,
      require_oauth_only: false,
      effective_multiplier: 1.0,
      ...overrides.group,
    },
    params: {
      lookback_days: 14,
      effective_lookback_days: 14,
      strategy: 'balanced',
      target_utilization: 0.95,
      wake_up_prior: 0.15,
      max_oversubscription: 3.5,
      skip_customized_users: false,
      timezone: 'Asia/Shanghai',
      window_mode: 'full_days',
      window_start: '2026-12-16T00:00:00+08:00',
      window_end: '2026-12-30T00:00:00+08:00',
      ...overrides.params,
    },
    pool: {
      estimated_capacity_7d: '1000.00',
      effective_capacity_7d: '1000.00',
      manual_override_used: false,
      admin_background_7d: '20.00',
      admin_background_1d: '5.00',
      skipped_customized_background_7d: '0.00',
      skipped_customized_background_1d: '0.00',
      other_historical_7d: '12.50',
      net_allocatable_7d: '930.00',
      net_allocatable_1d: '250.00',
      total_accounts: 4,
      healthy_accounts: 3,
      observed_accounts: 1,
      median_imputed_accounts: 1,
      unestimated_accounts: 1,
      accounts: [
        {
          account_id: 101,
          name: 'pro-alpha',
          auth_type: 'oauth',
          plan_type: 'pro',
          runtime_status: 'active',
          usage_7d_percent: 48.5,
          effective_pause_7d_threshold: 80,
          group_share: 1.0,
          window_total_cost: '97.0000',
          estimated_raw_full_7d: '200.00',
          usable_capacity_7d: '160.00',
          estimation_source: 'observed_7d',
          codex_7d_reset_at: new Date(Date.now() + 86_400_000 * 2).toISOString(),
        },
        {
          account_id: 102,
          name: 'pro-new',
          auth_type: 'oauth',
          plan_type: 'pro',
          runtime_status: 'active',
          usage_7d_percent: null,
          effective_pause_7d_threshold: 0,
          group_share: 0.5,
          window_total_cost: '0.0000',
          estimated_raw_full_7d: '200.00',
          usable_capacity_7d: '100.00',
          estimation_source: 'plan_median',
          codex_7d_reset_at: null,
        },
        {
          account_id: 103,
          name: 'apikey-backup',
          auth_type: 'apikey',
          plan_type: null,
          runtime_status: 'active',
          usage_7d_percent: null,
          effective_pause_7d_threshold: 0,
          group_share: 1.0,
          window_total_cost: '0.0000',
          estimated_raw_full_7d: null,
          usable_capacity_7d: '0.00',
          estimation_source: 'unestimated',
          codex_7d_reset_at: new Date(Date.now() - 60_000).toISOString(),
        },
        {
          account_id: 104,
          name: 'broken-oauth',
          auth_type: 'oauth',
          plan_type: 'plus',
          runtime_status: 'error',
          usage_7d_percent: null,
          effective_pause_7d_threshold: 80,
          group_share: 1.0,
          window_total_cost: '0.0000',
          estimated_raw_full_7d: null,
          usable_capacity_7d: '0.00',
          estimation_source: 'inactive_excluded',
          codex_7d_reset_at: null,
        },
      ],
      ...overrides.pool,
    },
    recommendation: {
      recommended_1d: '68.00',
      recommended_7d: '240.00',
      raw_1d: '68.40',
      raw_7d: '240.80',
      fair_share_1d: '38.00',
      fair_share_7d: '155.00',
      oversubscription_factor_7d: 1.55,
      effective_active_users_7d: 3.86,
      effective_active_users_1d: 2.95,
      daily_to_weekly_ratio: 0.2833,
      confidence: 'medium',
      warnings: ['分组内有 1 个健康账号缺少 7d 实测样本未计入自动估算'],
      ...overrides.recommendation,
    },
    simulation: {
      bound_user_count: 6,
      target_user_count: 6,
      active_user_count: 4,
      customized_user_count: 1,
      hist_weekly_cost: '520.00',
      hist_pool_utilization: 0.54,
      fair_share_simulated_utilization: 0.45,
      recommended_backtest_utilization: 0.53,
      recommended_theoretical_utilization: 0.94,
      capped_user_count: 1,
      hit_current_limit_count: 1,
      users: [
        {
          user_id: 1,
          email: 'heavy@example.com',
          username: 'heavy',
          team_id: 10,
          team_name: 'Platform',
          current_limit_1d: '40.00',
          current_limit_7d: '180.00',
          quota_customized: false,
          included_in_allocation: true,
          history_cost_nd: '480.0000',
          equivalent_7d_cost: '240.00',
          active_days: 10,
          peak_daily_cost: '75.00',
          effective_weight_7d: 1.0,
          hit_current_1d_limit: true,
          hit_current_7d_limit: true,
          simulated_cost_nd: '460.0000',
          would_be_capped: true,
          delta_7d_direction: 'increase',
        },
        {
          user_id: 2,
          email: 'custom@example.com',
          username: 'custom',
          team_id: 10,
          team_name: 'Platform',
          current_limit_1d: null,
          current_limit_7d: '300.00',
          quota_customized: true,
          included_in_allocation: true,
          history_cost_nd: '200.0000',
          equivalent_7d_cost: '100.00',
          active_days: 6,
          peak_daily_cost: '35.00',
          effective_weight_7d: 0.55,
          hit_current_1d_limit: false,
          hit_current_7d_limit: false,
          simulated_cost_nd: '200.0000',
          would_be_capped: false,
          delta_7d_direction: 'decrease',
        },
        {
          user_id: 3,
          email: 'unlim@example.com',
          username: 'unlim',
          team_id: 10,
          team_name: 'Platform',
          current_limit_1d: null,
          current_limit_7d: null,
          quota_customized: false,
          included_in_allocation: true,
          history_cost_nd: '40.0000',
          equivalent_7d_cost: '20.00',
          active_days: 2,
          peak_daily_cost: '20.00',
          effective_weight_7d: 0.25,
          hit_current_1d_limit: false,
          hit_current_7d_limit: false,
          simulated_cost_nd: '40.0000',
          would_be_capped: false,
          delta_7d_direction: 'from_unlimited',
        },
        {
          user_id: 4,
          email: 'same@example.com',
          username: 'same',
          team_id: 10,
          team_name: 'Platform',
          current_limit_1d: '68.00',
          current_limit_7d: '240.00',
          quota_customized: false,
          included_in_allocation: true,
          history_cost_nd: '0.0000',
          equivalent_7d_cost: '0.00',
          active_days: 0,
          peak_daily_cost: '0.00',
          effective_weight_7d: 0.15,
          hit_current_1d_limit: false,
          hit_current_7d_limit: false,
          simulated_cost_nd: '0.0000',
          would_be_capped: false,
          delta_7d_direction: 'unchanged',
        },
      ],
      ...overrides.simulation,
    },
    bound_teams: overrides.bound_teams ?? [
      {
        id: 10,
        name: 'Platform',
        default_quota_1d: '40.00',
        default_quota_7d: '180.00',
        is_multi_group: true,
        member_count: 6,
      },
    ],
  };
}

describe('GroupQuotaPlannerModal', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('loads recommendation on open, adjusts days/strategy/override/skipCustomized, switches WAI-ARIA tabs with keyboard, and applies with confirmation', async () => {
    const group = createGroupItem({ id: 7, name: 'Codex-Pro', status: 'active' });
    const onClose = vi.fn();
    const onApplied = vi.fn();

    const { router } = installFetchMock([
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation',
        handler: ({ json }) => {
          const parsed = json<{
            lookback_days?: number;
            strategy?: 'conservative' | 'balanced' | 'aggressive';
            skip_customized_users?: boolean;
            pool_capacity_7d_override?: string | null;
          }>();
          if (parsed.skip_customized_users) {
            return createRecommendationResponse({
              params: {
                ...createRecommendationResponse().params,
                skip_customized_users: true,
                lookback_days: parsed.lookback_days ?? 14,
                strategy: parsed.strategy ?? 'balanced',
              },
              pool: {
                ...createRecommendationResponse().pool,
                manual_override_used: Boolean(parsed.pool_capacity_7d_override),
                skipped_customized_background_7d: '100.00',
              },
              simulation: {
                ...createRecommendationResponse().simulation,
                target_user_count: 5,
                users: createRecommendationResponse().simulation.users.map((u) =>
                  u.quota_customized
                    ? { ...u, included_in_allocation: false, delta_7d_direction: 'skipped_customized' }
                    : u,
                ),
              },
            });
          }
          return createRecommendationResponse({
            params: {
              ...createRecommendationResponse().params,
              lookback_days: parsed.lookback_days ?? 14,
              strategy: parsed.strategy ?? 'balanced',
            },
            pool: {
              ...createRecommendationResponse().pool,
              manual_override_used: Boolean(parsed.pool_capacity_7d_override),
              effective_capacity_7d: parsed.pool_capacity_7d_override
                ? `${Number(parsed.pool_capacity_7d_override).toFixed(2)}`
                : '1000.00',
            },
          });
        },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation/apply',
        handler: {
          applied: true,
          updated_user_count: 5,
          skipped_customized_count: 1,
          updated_team_count: 1,
          quota_limit_1d: null,
          quota_limit_7d: '260',
        },
      },
    ]);

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={group} onClose={onClose} onApplied={onApplied} />,
      { token: 'admin-token' },
    );

    // Initial load & KPI rendering
    expect(await screen.findByText('智能配额测算 — Codex-Pro')).toBeInTheDocument();
    expect(await screen.findByText('$68')).toBeInTheDocument();
    expect(screen.getByText('$240')).toBeInTheDocument();
    expect(screen.getByText(/历史离队\/其他消耗/)).toBeInTheDocument();
    expect(screen.getByText('曾触顶')).toBeInTheDocument();
    expect(screen.getByText('温和削峰')).toBeInTheDocument();
    expect(screen.getByText('设限')).toBeInTheDocument();

    // Switch day preset & strategy radio & skipCustomized switch
    await user.click(screen.getByRole('button', { name: '30 天' }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/groups/7/quota-recommendation', 'POST')?.json()).toMatchObject({
        lookback_days: 30,
      });
    });

    await user.click(screen.getByRole('radio', { name: '极限压榨' }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/groups/7/quota-recommendation', 'POST')?.json()).toMatchObject({
        strategy: 'aggressive',
        target_utilization: 1,
      });
    });

    // WAI-ARIA radiogroup keyboard navigation (ArrowLeft / Home / End)
    const aggressiveRadio = screen.getByRole('radio', { name: '极限压榨' });
    expect(aggressiveRadio).toHaveAttribute('tabindex', '0');
    expect(screen.getByRole('radio', { name: '均衡推荐' })).toHaveAttribute('tabindex', '-1');
    fireEvent.keyDown(aggressiveRadio, { key: 'Home' });
    await waitFor(() => {
      expect(screen.getByRole('radio', { name: '保守稳健' })).toHaveAttribute('aria-checked', 'true');
    });
    fireEvent.keyDown(screen.getByRole('radio', { name: '保守稳健' }), { key: 'End' });
    await waitFor(() => {
      expect(screen.getByRole('radio', { name: '极限压榨' })).toHaveAttribute('aria-checked', 'true');
    });

    // Manual override + invalid input validation feedback
    const ovInput = screen.getByLabelText('号池7d总容量覆写');
    await user.type(ovInput, '-5');
    await user.click(screen.getByRole('button', { name: '重新测算' }));
    expect(await screen.findByText(/号池 7d 覆写容量无效/)).toBeInTheDocument();

    await user.clear(ovInput);
    await user.type(ovInput, '1500');
    await user.click(screen.getByRole('switch', { name: '跳过已手动定制过配额的成员' }));
    await waitFor(() => {
      expect(screen.getByText('已跳过定制')).toBeInTheDocument();
      expect(screen.getByText(/跳过定制背景/)).toBeInTheDocument();
    });

    // WAI-ARIA tabs keyboard navigation (ArrowRight, ArrowLeft, End, Home)
    const usersTab = screen.getByRole('tab', { name: /成员消耗与模拟/ });
    const accountsTab = screen.getByRole('tab', { name: /号池容量拆解/ });
    expect(usersTab).toHaveAttribute('aria-controls', 'quota-planner-panel-users');
    expect(accountsTab).not.toHaveAttribute('aria-controls');

    usersTab.focus();
    fireEvent.keyDown(usersTab, { key: 'ArrowRight' });
    expect(accountsTab).toHaveAttribute('aria-selected', 'true');
    expect(accountsTab).toHaveAttribute('aria-controls', 'quota-planner-panel-accounts');
    expect(await screen.findByText('pro-alpha')).toBeInTheDocument();
    expect(screen.getByText('7d 实测反推')).toBeInTheDocument();
    expect(screen.getByText('同套餐中位数')).toBeInTheDocument();
    expect(screen.getByText('缺少样本')).toBeInTheDocument();
    expect(screen.getByText('不可调度已排除')).toBeInTheDocument();
    // Minor #5: past codex_7d_reset_at must NOT render "现在后重置"
    expect(screen.queryByText(/现在后重置/)).not.toBeInTheDocument();

    fireEvent.keyDown(accountsTab, { key: 'Home' });
    expect(usersTab).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(usersTab, { key: 'End' });
    expect(accountsTab).toHaveAttribute('aria-selected', 'true');
    fireEvent.keyDown(accountsTab, { key: 'ArrowLeft' });
    expect(usersTab).toHaveAttribute('aria-selected', 'true');

    // Final tuning validation: 0 rejected, 1d > 7d rejected, single-dimension (only 7d) allowed
    const input1d = screen.getByLabelText('最终下发1d限额');
    const input7d = screen.getByLabelText('最终下发7d限额');
    const applyBtn = screen.getByRole('button', { name: '应用到绑定成员' });

    await user.clear(input1d);
    await user.type(input1d, '0');
    expect(applyBtn).toBeDisabled();
    expect(screen.getByText(/1d 限额无效/)).toBeInTheDocument();

    // Major #3: reject scientific notation and sub-penny precision
    fireEvent.change(input1d, { target: { value: '1e-7' } });
    expect(applyBtn).toBeDisabled();
    expect(screen.getByText(/1d 限额无效/)).toBeInTheDocument();

    fireEvent.change(input1d, { target: { value: '0.00001' } });
    expect(applyBtn).toBeDisabled();
    expect(screen.getByText(/1d 限额无效/)).toBeInTheDocument();

    await user.clear(input1d);
    await user.type(input1d, '300');
    expect(applyBtn).toBeDisabled();
    expect(screen.getByText(/1d 日限额不能大于 7d 周限额/)).toBeInTheDocument();

    // Clear 1d (single-dimension 7d = 260) + enable sync bound teams (shows multi-group warning)
    await user.clear(input1d);
    await user.clear(input7d);
    await user.type(input7d, '260');
    await user.click(screen.getByRole('switch', { name: '同步更新关联团队默认 1d/7d 配额' }));
    expect(screen.getByText(/同时绑定了多个活跃分组/)).toBeInTheDocument();

    expect(applyBtn).toBeEnabled();
    await user.click(applyBtn);

    // ConfirmDialog shows single-dimension keep-original notice, customized scope, & multi-group team notice
    expect(await screen.findByText('确认批量应用分组 1d / 7d 配额')).toBeInTheDocument();
    expect(screen.getByText(/已跳过 1 名已手动定制成员/)).toBeInTheDocument();
    expect(screen.getByText(/未填写的维度将保持各成员\/团队原值不变/)).toBeInTheDocument();
    expect(screen.getByText(/Platform（多分组）/)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '确认应用' }));
    await waitFor(() => {
      expect(onApplied).toHaveBeenCalledTimes(1);
      expect(onClose).toHaveBeenCalledTimes(1);
    });
    expect(router.lastCall('/api/v1/admin/groups/7/quota-recommendation/apply', 'POST')?.json()).toEqual({
      quota_limit_1d: null,
      quota_limit_7d: '260',
      sync_bound_teams_default_quota: true,
      skip_customized_users: true,
      lookback_days: 30,
      strategy: 'aggressive',
    });
  });

  it('handles API error retry, invalid parameter toasts, disabled group read-only mode, and empty states', async () => {
    const disabledGroup = createGroupItem({ id: 9, name: 'Legacy-Disabled', status: 'disabled' });
    let callCount = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.includes('/quota-recommendation')) {
          callCount += 1;
          if (callCount === 1) {
            return apiErrorResponse(429, 'QUOTA_PLANNER_RATE_LIMITED', 'rate limited');
          }
          return new Response(
            JSON.stringify(
              createRecommendationResponse({
                group: {
                  id: 9,
                  name: 'Legacy-Disabled',
                  status: 'disabled',
                  rate_multiplier: '1.0',
                  peak_rate_enabled: false,
                  require_oauth_only: false,
                  effective_multiplier: 1.0,
                },
                params: {
                  ...createRecommendationResponse().params,
                  window_mode: 'rolling_fallback',
                  effective_lookback_days: 1,
                },
                pool: {
                  ...createRecommendationResponse().pool,
                  estimated_capacity_7d: '0.00',
                  effective_capacity_7d: '0.00',
                  net_allocatable_7d: '0.00',
                  accounts: [],
                },
                recommendation: {
                  ...createRecommendationResponse().recommendation,
                  recommended_1d: null,
                  recommended_7d: null,
                  fair_share_1d: null,
                  fair_share_7d: null,
                  confidence: 'low',
                  warnings: ['当前分组尚未通过活跃团队绑定任何活跃普通成员'],
                },
                simulation: {
                  ...createRecommendationResponse().simulation,
                  bound_user_count: 0,
                  target_user_count: 0,
                  hist_pool_utilization: null,
                  fair_share_simulated_utilization: null,
                  recommended_backtest_utilization: null,
                  recommended_theoretical_utilization: null,
                  users: [],
                },
                bound_teams: [],
              }),
            ),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        return new Response(JSON.stringify({}), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={disabledGroup} onClose={vi.fn()} onApplied={vi.fn()} />,
      { token: 'admin-token' },
    );

    // First call errors with 429 localized message -> click Retry
    expect(await screen.findByText(/测算失败：配额测算请求过于频繁/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));

    // Disabled group read-only warning & empty user/account states
    expect(await screen.findByText(/当前路由分组处于已停用状态/)).toBeInTheDocument();
    expect(screen.getByText('当前分组暂无绑定的活跃普通成员')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '应用到绑定成员' })).toBeDisabled();

    await user.click(screen.getByRole('tab', { name: /号池容量拆解/ }));
    expect(await screen.findByText('当前分组尚未绑定上游 OpenAI 账号')).toBeInTheDocument();

    // Invalid custom days and target util rejected client-side before fetch
    const daysInput = screen.getByLabelText('自定义统计天数');
    await user.clear(daysInput);
    await user.type(daysInput, '120');
    await user.click(screen.getByRole('button', { name: '重新测算' }));
    expect(await screen.findByText('统计天数须为 1 至 90 之间的整数')).toBeInTheDocument();

    await user.clear(daysInput);
    await user.type(daysInput, '14');
    const utilInput = screen.getByLabelText('目标池利用率百分比');
    await user.clear(utilInput);
    await user.type(utilInput, '30');
    await user.click(screen.getByRole('button', { name: '重新测算' }));
    expect(await screen.findByText('目标利用率须在 50% 至 100% 之间')).toBeInTheDocument();
  });

  it('discards stale out-of-order calculation responses when parameters change rapidly', async () => {
    const group = createGroupItem({ id: 7, name: 'Codex-Pro', status: 'active' });
    const resolvers: Array<(res: Response) => void> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn(
        () =>
          new Promise<Response>((resolve) => {
            resolvers.push(resolve);
          }),
      ),
    );

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={group} onClose={vi.fn()} onApplied={vi.fn()} />,
      { token: 'admin-token' },
    );

    await waitFor(() => expect(resolvers.length).toBe(1));
    await user.click(screen.getByRole('button', { name: '7 天' }));
    await waitFor(() => expect(resolvers.length).toBe(2));

    // Resolve newer request (2nd) first with $310, then older request (1st) with $111
    resolvers[1](
      new Response(
        JSON.stringify(
          createRecommendationResponse({
            recommendation: {
              ...createRecommendationResponse().recommendation,
              recommended_7d: '310.00',
              recommended_1d: '88.00',
            },
          }),
        ),
        { status: 200, headers: { 'content-type': 'application/json' } },
      ),
    );
    expect(await screen.findByText('$310')).toBeInTheDocument();

    resolvers[0](
      new Response(
        JSON.stringify(
          createRecommendationResponse({
            recommendation: {
              ...createRecommendationResponse().recommendation,
              recommended_7d: '111.00',
              recommended_1d: '22.00',
            },
          }),
        ),
        { status: 200, headers: { 'content-type': 'application/json' } },
      ),
    );

    // Latest value must remain $310, never overwritten by stale $111
    await waitFor(() => {
      expect(screen.getByText('$310')).toBeInTheDocument();
      expect(screen.queryByText('$111')).not.toBeInTheDocument();
    });
  });

  it('handles apply failure toast and keeps dialog open for retry', async () => {
    const group = createGroupItem({ id: 7, name: 'Codex-Pro', status: 'active' });
    const onClose = vi.fn();

    installFetchMock([
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation',
        handler: createRecommendationResponse(),
      },
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation/apply',
        handler: () => apiErrorResponse(409, 'GROUP_DISABLED', 'disabled'),
      },
    ]);

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={group} onClose={onClose} onApplied={vi.fn()} />,
      { token: 'admin-token' },
    );

    expect(await screen.findByText('$240')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '应用到绑定成员' }));
    await user.click(await screen.findByRole('button', { name: '确认应用' }));

    expect(await screen.findByText(/目标路由分组已停用/)).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('blocks apply when skipCustomized diverges after failed recalc, resets state on direct group switch, and guards apply re-entrancy', async () => {
    const groupA = createGroupItem({ id: 7, name: 'Group-A', status: 'active' });
    const groupB = createGroupItem({ id: 8, name: 'Group-B', status: 'active' });
    let recCalls = 0;
    let applyCalls = 0;
    let resolveApply!: (r: Response) => void;

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (url.includes('/groups/7/quota-recommendation/apply')) {
          applyCalls += 1;
          return new Promise<Response>((resolve) => {
            resolveApply = resolve;
          });
        }
        if (url.includes('/groups/7/quota-recommendation')) {
          recCalls += 1;
          if (recCalls === 2) {
            return apiErrorResponse(429, 'QUOTA_PLANNER_RATE_LIMITED', 'rate limited');
          }
          return new Response(JSON.stringify(createRecommendationResponse()), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          });
        }
        if (url.includes('/groups/8/quota-recommendation')) {
          return apiErrorResponse(500, 'DATABASE_ERROR', 'db down');
        }
        return new Response(JSON.stringify({}), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const onClose = vi.fn();
    const onApplied = vi.fn();
    const { user, rerender } = renderWithProviders(
      <GroupQuotaPlannerModal group={groupA} onClose={onClose} onApplied={onApplied} />,
      { token: 'admin-token' },
    );

    expect(await screen.findByText('$240')).toBeInTheDocument();

    // Major #2: toggle skipCustomized -> 2nd recalc fails with 429 -> apply MUST be disabled due to divergence
    await user.click(screen.getByRole('switch', { name: '跳过已手动定制过配额的成员' }));
    expect(await screen.findByText(/「跳过已定制成员」设置已变更/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '应用到绑定成员' })).toBeDisabled();

    // Toggle back -> 3rd recalc succeeds -> apply enabled again; verify double-click re-entrancy guard
    await user.click(screen.getByRole('switch', { name: '跳过已手动定制过配额的成员' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '应用到绑定成员' })).toBeEnabled());

    await user.click(screen.getByRole('button', { name: '应用到绑定成员' }));
    const confirmBtn = await screen.findByRole('button', { name: '确认应用' });
    fireEvent.click(confirmBtn);
    fireEvent.click(confirmBtn);
    expect(applyCalls).toBe(1);

    resolveApply(
      new Response(
        JSON.stringify({
          applied: true,
          updated_user_count: 6,
          skipped_customized_count: 0,
          updated_team_count: 0,
          quota_limit_1d: '68',
          quota_limit_7d: '240',
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      ),
    );
    await waitFor(() => expect(onApplied).toHaveBeenCalledTimes(1));

    // Minor #4: switching directly from Group-A to Group-B immediately clears Group-A data & blocks stale submit
    rerender(<GroupQuotaPlannerModal group={groupB} onClose={onClose} onApplied={onApplied} />);
    await waitFor(() => {
      expect(screen.queryByText('$240')).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: '应用到绑定成员' })).toBeDisabled();
    });
  });

  it('shows last calculated timestamp, manual recalc toast feedback (with/without quota), and Enter key trigger', async () => {
    const group = createGroupItem({ id: 7, name: 'Codex-Pro', status: 'active' });
    let callCount = 0;

    installFetchMock([
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation',
        handler: ({ json }) => {
          callCount += 1;
          const body = json<{ pool_capacity_7d_override?: string | null }>() ?? {};
          if (callCount === 3) {
            return createRecommendationResponse({
              pool: {
                ...createRecommendationResponse().pool,
                estimated_capacity_7d: '0.00',
                effective_capacity_7d: '0.00',
                net_allocatable_7d: '0.00',
                net_allocatable_1d: '0.00',
                observed_accounts: 0,
              },
              recommendation: {
                ...createRecommendationResponse().recommendation,
                recommended_1d: null,
                recommended_7d: null,
              },
            });
          }
          if (body.pool_capacity_7d_override === '2000') {
            return createRecommendationResponse({
              recommendation: {
                ...createRecommendationResponse().recommendation,
                recommended_1d: '120',
                recommended_7d: '450',
              },
            });
          }
          return createRecommendationResponse();
        },
      },
    ]);

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={group} onClose={vi.fn()} onApplied={vi.fn()} />,
      { token: 'admin-token' },
    );

    // Initial load displays timestamp without manual toast
    expect(await screen.findByText(/测算于 \d{2}:\d{2}:\d{2}/)).toBeInTheDocument();
    expect(screen.queryByText(/已完成重新测算/)).not.toBeInTheDocument();

    // Clicking 重新测算 displays success toast with recommended 1d/7d
    await user.click(screen.getByRole('button', { name: '重新测算' }));
    expect(await screen.findByText(/已完成重新测算（推荐 1d \$68 \/ 7d \$240）/)).toBeInTheDocument();

    // Clicking 重新测算 when capacity is $0 displays info toast
    await user.click(screen.getByRole('button', { name: '重新测算' }));
    expect(
      await screen.findByText('已完成重新测算，当前暂无可分配额度，请查看下方提示'),
    ).toBeInTheDocument();

    // Pressing Enter inside override input triggers manual recalc
    const overrideInput = screen.getByLabelText('号池7d总容量覆写');
    await user.clear(overrideInput);
    await user.type(overrideInput, '2000{Enter}');
    expect(await screen.findByText(/已完成重新测算（推荐 1d \$120 \/ 7d \$450）/)).toBeInTheDocument();
    expect(callCount).toBe(4);
  });

  it('guards IME Enter composition, formats single-dimension manual toast without ∞, handles unknown enum fallbacks, and blocks Enter during loading', async () => {
    const group = createGroupItem({ id: 7, name: 'Codex-Pro', status: 'active' });
    let calls = 0;
    let resolveInFlight!: (r: Response) => void;

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === 'string' ? input : input.toString();
        if (!url.includes('/groups/7/quota-recommendation')) {
          return new Response(JSON.stringify({}), { status: 200 });
        }
        calls += 1;
        if (calls === 1) {
          // Return single-dimension recommendation + unknown confidence/estimation_source to exercise defensive fallbacks
          const base = createRecommendationResponse();
          return new Response(
            JSON.stringify({
              ...base,
              pool: {
                ...base.pool,
                accounts: [
                  {
                    ...base.pool.accounts[0],
                    estimation_source: 'future_unknown_source' as unknown as 'observed_7d',
                  },
                ],
              },
              recommendation: {
                ...base.recommendation,
                recommended_1d: null,
                recommended_7d: '240',
                confidence: 'future_unknown_level' as unknown as 'low',
              },
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        if (calls === 2) {
          return new Promise<Response>((resolve) => {
            resolveInFlight = resolve;
          });
        }
        return new Response(JSON.stringify(createRecommendationResponse()), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }),
    );

    const { user } = renderWithProviders(
      <GroupQuotaPlannerModal group={group} onClose={vi.fn()} onApplied={vi.fn()} />,
      { token: 'admin-token' },
    );

    // Defensive fallback renders unknown confidence as low ('置信度低') and unknown account source as '缺少样本'
    expect(await screen.findByText('置信度低')).toBeInTheDocument();
    await user.click(screen.getByRole('tab', { name: /号池容量拆解/ }));
    expect(await screen.findByText('缺少样本')).toBeInTheDocument();

    // IME composing Enter (isComposing or keyCode 229) must NOT trigger recalc
    const daysInput = screen.getByLabelText('自定义统计天数');
    fireEvent.keyDown(daysInput, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(daysInput, { key: 'Enter', keyCode: 229 });
    expect(calls).toBe(1);

    // Normal Enter starts call #2; pressing Enter again while loading must NOT trigger call #3
    fireEvent.keyDown(daysInput, { key: 'Enter' });
    expect(calls).toBe(2);
    fireEvent.keyDown(daysInput, { key: 'Enter' });
    expect(calls).toBe(2);

    // Resolve call #2 with single-dimension recommendation (1d = null, 7d = 240) -> toast must use '—', NEVER '∞'
    const singleDim = createRecommendationResponse({
      recommendation: {
        ...createRecommendationResponse().recommendation,
        recommended_1d: null,
        recommended_7d: '240',
      },
    });
    resolveInFlight(
      new Response(JSON.stringify(singleDim), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    expect(await screen.findByText('已完成重新测算（推荐 1d — / 7d $240）')).toBeInTheDocument();
  });
});
