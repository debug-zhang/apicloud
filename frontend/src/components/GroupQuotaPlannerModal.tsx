import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { AlertTriangle, Calculator, RefreshCw, Server, Users } from 'lucide-react';
import { apiFetch } from '../api/client';
import type {
  ApplyGroupQuotaResponse,
  CapacityEstimationSource,
  GroupItem,
  GroupQuotaRecommendationResponse,
  QuotaPlannerStrategy,
} from '../types';
import {
  formatMultiplier,
  formatPct,
  formatQuotaUsd,
  formatResetCountdown,
  formatUsd,
  toNum,
} from '../utils/format';
import { AccountStatusBadge } from './AccountStatusBadge';
import { ConfirmDialog } from './ConfirmDialog';
import { ModalDialog, isImeComposing } from './ModalDialog';
import { Switch } from './Switch';
import { useToast } from './ToastProvider';

interface GroupQuotaPlannerModalProps {
  group: GroupItem | null;
  onClose: () => void;
  onApplied: () => void;
}

const DAY_PRESETS = [7, 14, 30] as const;

const STRATEGY_OPTIONS: Array<{
  value: QuotaPlannerStrategy;
  label: string;
  defaultUtilPct: string;
  hint: string;
}> = [
  { value: 'conservative', label: '保守稳健', defaultUtilPct: '85', hint: '高安全余量，防突发打满' },
  { value: 'balanced', label: '均衡推荐', defaultUtilPct: '95', hint: '兼顾最大化利用与缓冲' },
  { value: 'aggressive', label: '极限压榨', defaultUtilPct: '100', hint: '力求吃满号池零浪费' },
];

const SOURCE_LABELS: Record<CapacityEstimationSource, { label: string; tone: string }> = {
  observed_7d: {
    label: '7d 实测反推',
    tone: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]',
  },
  plan_median: {
    label: '同套餐中位数',
    tone: 'bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]',
  },
  unestimated: {
    label: '缺少样本',
    tone: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]',
  },
  inactive_excluded: {
    label: '不可调度已排除',
    tone: 'bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)]',
  },
};

const CONFIDENCE_META: Record<'high' | 'medium' | 'low', { label: string; cls: string }> = {
  high: { label: '置信度高', cls: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]' },
  medium: { label: '置信度中', cls: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]' },
  low: { label: '置信度低', cls: 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]' },
};

function deltaDirectionBadge(dir: string): { label: string; cls: string } {
  if (dir === 'increase') {
    return { label: '上调', cls: 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]' };
  }
  if (dir === 'decrease') {
    return { label: '收紧', cls: 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]' };
  }
  if (dir === 'from_unlimited') {
    return { label: '设限', cls: 'bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]' };
  }
  if (dir === 'skipped_customized') {
    return { label: '已跳过定制', cls: 'bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)]' };
  }
  if (dir === 'unchanged') {
    return { label: '不变', cls: 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]' };
  }
  return { label: '—', cls: 'bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)]' };
}

const STRICT_USD_RE = /^\d+(?:\.\d{1,4})?$/;

function isFutureIso(iso: string | null | undefined): boolean {
  if (!iso) return false;
  const ts = Date.parse(iso);
  return Number.isFinite(ts) && ts > Date.now();
}

function formatHms(d: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function normalizeDecimalLiteral(trimmed: string): string {
  const [intPart, fracPart] = trimmed.split('.');
  const cleanInt = intPart.replace(/^0+(?=\d)/, '') || '0';
  if (!fracPart) return cleanInt;
  const cleanFrac = fracPart.replace(/0+$/, '');
  return cleanFrac ? `${cleanInt}.${cleanFrac}` : cleanInt;
}

function parseOptionalPositiveUsd(raw: string): {
  ok: boolean;
  value: number | null;
  normalized: string | null;
  error?: string;
} {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: null, normalized: null };
  if (!STRICT_USD_RE.test(trimmed)) {
    return {
      ok: false,
      value: null,
      normalized: null,
      error: '仅支持最多 4 位小数的正十进制数值（不支持科学计数法）',
    };
  }
  const num = Number(trimmed);
  if (!Number.isFinite(num) || num < 0.01) {
    return { ok: false, value: null, normalized: null, error: '金额不能小于 $0.01' };
  }
  if (num > 10_000_000) {
    return { ok: false, value: null, normalized: null, error: '金额不能超过 $10,000,000' };
  }
  return { ok: true, value: num, normalized: normalizeDecimalLiteral(trimmed) };
}

export function GroupQuotaPlannerModal({
  group,
  onClose,
  onApplied,
}: GroupQuotaPlannerModalProps) {
  const toast = useToast();
  const toastRef = useRef(toast);
  toastRef.current = toast;

  // Planner input controls
  const [lookbackDays, setLookbackDays] = useState('14');
  const [strategy, setStrategy] = useState<QuotaPlannerStrategy>('balanced');
  const [targetUtilPct, setTargetUtilPct] = useState('95');
  const [poolOverride, setPoolOverride] = useState('');
  const [skipCustomized, setSkipCustomized] = useState(false);

  // Result & loading state
  const [data, setData] = useState<GroupQuotaRecommendationResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [lastCalculatedAt, setLastCalculatedAt] = useState<Date | null>(null);

  // Detail tabs (strict WAI-ARIA Tabs)
  const [detailTab, setDetailTab] = useState<'users' | 'accounts'>('users');
  const usersTabRef = useRef<HTMLButtonElement>(null);
  const accountsTabRef = useRef<HTMLButtonElement>(null);
  const strategyRadioRefs = useRef<Array<HTMLButtonElement | null>>([]);

  // Apply controls
  const [apply1d, setApply1d] = useState('');
  const [apply7d, setApply7d] = useState('');
  const [syncTeams, setSyncTeams] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [applying, setApplying] = useState(false);
  const applyBusyRef = useRef(false);

  // Race & mount guards
  const reqSeqRef = useRef(0);
  const abortRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runCalculation = useCallback(
    async (
      targetGroup: GroupItem,
      opts: {
        daysStr: string;
        strat: QuotaPlannerStrategy;
        utilPctStr: string;
        overrideStr: string;
        skipCust: boolean;
        manual?: boolean;
      },
    ) => {
      const days = Number(opts.daysStr.trim());
      if (!Number.isInteger(days) || days < 1 || days > 90) {
        toastRef.current.error(new Error('统计天数须为 1 至 90 之间的整数'));
        return;
      }
      const utilPct = Number(opts.utilPctStr.trim());
      if (!Number.isFinite(utilPct) || utilPct < 50 || utilPct > 100) {
        toastRef.current.error(new Error('目标利用率须在 50% 至 100% 之间'));
        return;
      }
      const ovCheck = parseOptionalPositiveUsd(opts.overrideStr);
      if (!ovCheck.ok) {
        toastRef.current.error(new Error(`号池 7d 覆写容量无效：${ovCheck.error}`));
        return;
      }

      abortRef.current?.abort();
      const controller = new AbortController();
      abortRef.current = controller;
      const seq = ++reqSeqRef.current;

      setLoading(true);
      setErrorMsg(null);
      try {
        const res = await apiFetch<GroupQuotaRecommendationResponse>(
          `/api/v1/admin/groups/${targetGroup.id}/quota-recommendation`,
          {
            method: 'POST',
            signal: controller.signal,
            body: JSON.stringify({
              lookback_days: days,
              strategy: opts.strat,
              target_utilization: Number((utilPct / 100).toFixed(4)),
              pool_capacity_7d_override: ovCheck.normalized,
              skip_customized_users: opts.skipCust,
            }),
          },
        );
        if (seq !== reqSeqRef.current) return;
        setData(res);
        setLastCalculatedAt(new Date());
        setApply1d(
          res.recommendation.recommended_1d != null
            ? String(Number(res.recommendation.recommended_1d))
            : '',
        );
        setApply7d(
          res.recommendation.recommended_7d != null
            ? String(Number(res.recommendation.recommended_7d))
            : '',
        );
        if (opts.manual) {
          const r1 = res.recommendation.recommended_1d;
          const r7 = res.recommendation.recommended_7d;
          if (r1 != null || r7 != null) {
            const r1Text = r1 != null ? formatQuotaUsd(r1) : '—';
            const r7Text = r7 != null ? formatQuotaUsd(r7) : '—';
            toastRef.current.success(`已完成重新测算（推荐 1d ${r1Text} / 7d ${r7Text}）`);
          } else {
            toastRef.current.toast('已完成重新测算，当前暂无可分配额度，请查看下方提示', 'info');
          }
        }
      } catch (err) {
        if (seq !== reqSeqRef.current) return;
        if (err instanceof DOMException && err.name === 'AbortError') return;
        setErrorMsg(err instanceof Error ? err.message : '配额测算失败，请重试');
      } finally {
        if (seq === reqSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [],
  );

  // Reset and run initial calculation whenever modal opens or switches target group
  useEffect(() => {
    abortRef.current?.abort();
    reqSeqRef.current += 1;
    setData(null);
    setErrorMsg(null);
    setLastCalculatedAt(null);
    setApply1d('');
    setApply7d('');
    setConfirmOpen(false);
    if (!group) {
      return;
    }
    setLookbackDays('14');
    setStrategy('balanced');
    setTargetUtilPct('95');
    setPoolOverride('');
    setSkipCustomized(false);
    setSyncTeams(false);
    setDetailTab('users');
    void runCalculation(group, {
      daysStr: '14',
      strat: 'balanced',
      utilPctStr: '95',
      overrideStr: '',
      skipCust: false,
    });
    return () => {
      abortRef.current?.abort();
      reqSeqRef.current += 1;
    };
  }, [group, runCalculation]);

  const selectStrategy = (next: QuotaPlannerStrategy) => {
    const meta = STRATEGY_OPTIONS.find((s) => s.value === next)!;
    setStrategy(next);
    setTargetUtilPct(meta.defaultUtilPct);
    if (group) {
      void runCalculation(group, {
        daysStr: lookbackDays,
        strat: next,
        utilPctStr: meta.defaultUtilPct,
        overrideStr: poolOverride,
        skipCust: skipCustomized,
      });
    }
  };

  const handleStrategyKeyDown = (e: KeyboardEvent<HTMLButtonElement>, idx: number) => {
    let nextIdx: number | null = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
      nextIdx = (idx + 1) % STRATEGY_OPTIONS.length;
    } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
      nextIdx = (idx - 1 + STRATEGY_OPTIONS.length) % STRATEGY_OPTIONS.length;
    } else if (e.key === 'Home') {
      nextIdx = 0;
    } else if (e.key === 'End') {
      nextIdx = STRATEGY_OPTIONS.length - 1;
    }
    if (nextIdx === null) return;
    e.preventDefault();
    selectStrategy(STRATEGY_OPTIONS[nextIdx].value);
    strategyRadioRefs.current[nextIdx]?.focus();
  };

  const selectDaysPreset = (days: number) => {
    const str = String(days);
    setLookbackDays(str);
    if (group) {
      void runCalculation(group, {
        daysStr: str,
        strat: strategy,
        utilPctStr: targetUtilPct,
        overrideStr: poolOverride,
        skipCust: skipCustomized,
      });
    }
  };

  const toggleSkipCustomized = (checked: boolean) => {
    setSkipCustomized(checked);
    if (group) {
      void runCalculation(group, {
        daysStr: lookbackDays,
        strat: strategy,
        utilPctStr: targetUtilPct,
        overrideStr: poolOverride,
        skipCust: checked,
      });
    }
  };

  const triggerManualRecalc = () => {
    if (!group || loading) return;
    void runCalculation(group, {
      daysStr: lookbackDays,
      strat: strategy,
      utilPctStr: targetUtilPct,
      overrideStr: poolOverride,
      skipCust: skipCustomized,
      manual: true,
    });
  };

  const handleParamInputKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (isImeComposing(e.nativeEvent)) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      triggerManualRecalc();
    }
  };

  const handleTabKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    const order: Array<'users' | 'accounts'> = ['users', 'accounts'];
    const refs = { users: usersTabRef, accounts: accountsTabRef };
    const idx = order.indexOf(detailTab);
    let next: 'users' | 'accounts' | null = null;
    if (e.key === 'ArrowRight') next = order[(idx + 1) % order.length];
    else if (e.key === 'ArrowLeft') next = order[(idx - 1 + order.length) % order.length];
    else if (e.key === 'Home') next = order[0];
    else if (e.key === 'End') next = order[order.length - 1];
    if (!next) return;
    e.preventDefault();
    setDetailTab(next);
    refs[next].current?.focus();
  };

  const applyValidation = useMemo(() => {
    if (!group || !data || data.group.id !== group.id) {
      return { canApply: false, reason: '等待测算完成' };
    }
    if (data.group.status !== 'active') {
      return { canApply: false, reason: '该分组已停用，仅支持只读测算，不可批量应用' };
    }
    if (data.params.skip_customized_users !== skipCustomized) {
      return {
        canApply: false,
        reason: '「跳过已定制成员」设置已变更，请先点击重新测算以同步目标人数与推荐限额',
      };
    }
    const q1 = parseOptionalPositiveUsd(apply1d);
    const q7 = parseOptionalPositiveUsd(apply7d);
    if (!q1.ok) return { canApply: false, reason: `1d 限额无效：${q1.error}` };
    if (!q7.ok) return { canApply: false, reason: `7d 限额无效：${q7.error}` };
    if (q1.value === null && q7.value === null) {
      return { canApply: false, reason: '请至少填写 1d 或 7d 限额之一（且必须不小于 $0.01）' };
    }
    if (q1.value !== null && q7.value !== null && q1.value > q7.value) {
      return { canApply: false, reason: '1d 日限额不能大于 7d 周限额' };
    }
    const targetUsers = data.simulation.target_user_count;
    const targetTeams = syncTeams ? data.bound_teams.length : 0;
    if (targetUsers === 0 && targetTeams === 0) {
      return { canApply: false, reason: '当前没有可更新的目标成员或团队' };
    }
    return {
      canApply: true,
      q1: q1.value,
      q7: q7.value,
      q1Str: q1.normalized,
      q7Str: q7.normalized,
      targetUsers,
      targetTeams,
    };
  }, [group, data, skipCustomized, apply1d, apply7d, syncTeams]);

  const handleConfirmApply = async () => {
    if (!group || !data || !applyValidation.canApply || applyBusyRef.current) return;
    applyBusyRef.current = true;
    setApplying(true);
    try {
      const res = await apiFetch<ApplyGroupQuotaResponse>(
        `/api/v1/admin/groups/${group.id}/quota-recommendation/apply`,
        {
          method: 'POST',
          body: JSON.stringify({
            quota_limit_1d: applyValidation.q1Str ?? null,
            quota_limit_7d: applyValidation.q7Str ?? null,
            sync_bound_teams_default_quota: syncTeams,
            skip_customized_users: data.params.skip_customized_users,
            lookback_days: data.params.lookback_days,
            strategy: data.params.strategy,
          }),
        },
      );
      if (!mountedRef.current) return;
      setConfirmOpen(false);
      onApplied();
      const teamPart = res.updated_team_count > 0 ? `，同步 ${res.updated_team_count} 个团队默认配额` : '';
      const skipPart =
        res.skipped_customized_count > 0 ? `（跳过 ${res.skipped_customized_count} 名已定制成员）` : '';
      toastRef.current.success(
        `已为「${group.name}」更新 ${res.updated_user_count} 名活跃成员配额${teamPart}${skipPart}`,
      );
      onClose();
    } catch (err) {
      if (mountedRef.current) {
        toastRef.current.error(err, '批量应用配额失败');
      }
    } finally {
      applyBusyRef.current = false;
      if (mountedRef.current) {
        setApplying(false);
      }
    }
  };

  const multiGroupTeams = useMemo(
    () => (data?.bound_teams ?? []).filter((t) => t.is_multi_group),
    [data],
  );

  const utilBars = useMemo(() => {
    if (!data) return [];
    return [
      {
        label: '历史实际消耗',
        val: data.simulation.hist_pool_utilization,
        cls: 'bg-[var(--text-tertiary)]',
      },
      {
        label: '保守均分回测',
        val: data.simulation.fair_share_simulated_utilization,
        cls: 'bg-[var(--sem-amber)]',
      },
      {
        label: '推荐方案回测',
        val: data.simulation.recommended_backtest_utilization,
        cls: 'bg-[var(--brand-primary)]',
      },
      {
        label: '推荐方案理论上限',
        val: data.simulation.recommended_theoretical_utilization,
        cls: 'bg-[var(--sem-green)]',
      },
    ];
  }, [data]);

  const confirmDescription = useMemo(() => {
    if (!group || !data || !applyValidation.canApply) return '';
    const q1Text = applyValidation.q1 !== null && applyValidation.q1 !== undefined ? formatQuotaUsd(applyValidation.q1) : '保持原值';
    const q7Text = applyValidation.q7 !== null && applyValidation.q7 !== undefined ? formatQuotaUsd(applyValidation.q7) : '保持原值';
    const hasOmittedDim = applyValidation.q1 === null || applyValidation.q7 === null;
    const custCount = data.simulation.customized_user_count;
    return (
      <div className="flex flex-col gap-2 text-[13px]">
        <p>
          确认将以下限额批量应用至分组「<strong className="text-[var(--text-primary)]">{group.name}</strong>」绑定的{' '}
          <strong className="font-mono-num text-[var(--text-primary)]">{applyValidation.targetUsers}</strong> 名活跃普通成员
          {custCount > 0
            ? data.params.skip_customized_users
              ? `（已跳过 ${custCount} 名已手动定制成员）`
              : `（含 ${custCount} 名已手动定制成员）`
            : ''}
          ？
        </p>
        <div className="rounded-lg bg-[var(--bg-surface-alt)] px-3 py-2 font-mono-num text-[12px] flex flex-wrap gap-4">
          <span>1d 日限额：{q1Text}</span>
          <span>7d 周限额：{q7Text}</span>
        </div>
        {hasOmittedDim && (
          <p className="text-[12px] text-[var(--text-secondary)]">
            未填写的维度将保持各成员/团队原值不变，不会被清空为无限额。
          </p>
        )}
        {syncTeams && data.bound_teams.length > 0 && (
          <p className="text-[12px] text-[var(--sem-amber)]">
            同时更新 {data.bound_teams.length} 个关联团队的默认 1d/7d 配额：
            {data.bound_teams.map((t) => `${t.name}${t.is_multi_group ? '（多分组）' : ''}`).join('、')}。
          </p>
        )}
        <p className="text-[12px] text-[var(--text-tertiary)]">
          安全保证：不会修改超级管理员、已停用或待入队成员的配额；Redis 已用进度原地保留不丢失。
        </p>
      </div>
    );
  }, [group, data, applyValidation, syncTeams]);

  return (
    <>
      <ModalDialog
        open={Boolean(group)}
        onClose={onClose}
        title={`智能配额测算 — ${group?.name ?? ''}`}
        icon={<Calculator className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />}
        ariaLabel="分组智能配额测算"
        maxWidth="max-w-4xl"
        busy={applying || confirmOpen}
        footer={
          <div className="w-full flex flex-wrap items-center justify-between gap-3">
            <span className="text-[12px] text-[var(--text-tertiary)]">
              {applyValidation.canApply
                ? `将更新 ${applyValidation.targetUsers} 名活跃普通成员${syncTeams && applyValidation.targetTeams ? ` + ${applyValidation.targetTeams} 个团队默认值` : ''}（自动跳过超管）`
                : applyValidation.reason}
            </span>
            <div className="flex items-center gap-2 ml-auto">
              <button
                type="button"
                disabled={applying}
                onClick={onClose}
                className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
              >
                关闭
              </button>
              <button
                type="button"
                disabled={!applyValidation.canApply || loading || applying}
                onClick={() => setConfirmOpen(true)}
                className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50"
              >
                应用到绑定成员
              </button>
            </div>
          </div>
        }
      >
        {group && (
          <div className="flex flex-col gap-4">
            {/* Parameter Controls */}
            <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/40 p-4 flex flex-col gap-3">
              <div className="flex flex-wrap items-end gap-3">
                <div className="flex flex-col gap-1">
                  <span className="text-[12px] text-[var(--text-secondary)]">观察窗口（最近 N 天）</span>
                  <div className="flex items-center gap-1.5">
                    {DAY_PRESETS.map((d) => {
                      const active = lookbackDays === String(d);
                      return (
                        <button
                          key={d}
                          type="button"
                          aria-pressed={active}
                          onClick={() => selectDaysPreset(d)}
                          className={`px-2.5 py-1.5 rounded-lg text-[12px] font-mono-num border cursor-pointer transition-colors ${
                            active
                              ? 'bg-[var(--brand-primary)] text-[var(--on-brand)] border-[var(--brand-primary)]'
                              : 'bg-[var(--bg-surface)] text-[var(--text-secondary)] border-[var(--border-hairline)] hover:bg-[var(--bg-surface-hover)]'
                          }`}
                        >
                          {d} 天
                        </button>
                      );
                    })}
                    <input
                      aria-label="自定义统计天数"
                      type="number"
                      min={1}
                      max={90}
                      value={lookbackDays}
                      onChange={(e) => setLookbackDays(e.target.value)}
                      onKeyDown={handleParamInputKeyDown}
                      className="g-input w-20 py-1.5 px-2 text-[12px] font-mono-num bg-[var(--bg-surface)]"
                    />
                  </div>
                </div>

                <div className="flex flex-col gap-1">
                  <span className="text-[12px] text-[var(--text-secondary)]">超售策略档位</span>
                  <div
                    role="radiogroup"
                    aria-label="超售策略档位"
                    className="inline-flex items-center rounded-lg bg-[var(--bg-surface)] p-0.5 border border-[var(--border-hairline)]"
                  >
                    {STRATEGY_OPTIONS.map((opt, idx) => {
                      const checked = strategy === opt.value;
                      return (
                        <button
                          key={opt.value}
                          ref={(el) => {
                            strategyRadioRefs.current[idx] = el;
                          }}
                          type="button"
                          role="radio"
                          tabIndex={checked ? 0 : -1}
                          aria-checked={checked}
                          title={opt.hint}
                          onClick={() => selectStrategy(opt.value)}
                          onKeyDown={(e) => handleStrategyKeyDown(e, idx)}
                          className={`px-2.5 py-1 rounded-md text-[12px] font-medium cursor-pointer transition-colors whitespace-nowrap ${
                            checked
                              ? 'bg-[var(--brand-primary)] text-[var(--on-brand)]'
                              : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                          }`}
                        >
                          {opt.label}
                        </button>
                      );
                    })}
                  </div>
                </div>

                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  目标池利用率 (%)
                  <input
                    aria-label="目标池利用率百分比"
                    type="number"
                    min={50}
                    max={100}
                    step={1}
                    value={targetUtilPct}
                    onChange={(e) => setTargetUtilPct(e.target.value)}
                    onKeyDown={handleParamInputKeyDown}
                    className="g-input w-24 py-1.5 px-2.5 text-[12px] font-mono-num bg-[var(--bg-surface)]"
                  />
                </label>

                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] flex-1 min-w-[160px]">
                  号池 7d 总容量覆写（USD，留空自动反推）
                  <input
                    aria-label="号池7d总容量覆写"
                    type="number"
                    min="0.01"
                    step="any"
                    value={poolOverride}
                    onChange={(e) => setPoolOverride(e.target.value)}
                    onKeyDown={handleParamInputKeyDown}
                    placeholder={
                      data
                        ? `自动推算 ${formatUsd(data.pool.estimated_capacity_7d)}`
                        : '自动反推号池 7d 可用容量'
                    }
                    className="g-input py-1.5 px-2.5 text-[12px] font-mono-num bg-[var(--bg-surface)]"
                  />
                </label>

                <button
                  type="button"
                  disabled={loading}
                  onClick={triggerManualRecalc}
                  className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
                >
                  <RefreshCw className={`w-3.5 h-3.5 ${loading ? 'animate-spin' : ''}`} />
                  {loading ? '测算中…' : '重新测算'}
                </button>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 pt-2 border-t border-[var(--border-hairline)] text-[12px]">
                <div className="flex items-center gap-2">
                  <Switch
                    checked={skipCustomized}
                    onChange={toggleSkipCustomized}
                    ariaLabel="跳过已手动定制过配额的成员"
                  />
                  <span className="text-[var(--text-secondary)]">
                    测算与应用均跳过已手动定制配额的成员
                    {data ? `（共 ${data.simulation.customized_user_count} 人）` : ''}
                  </span>
                </div>
                {data && (
                  <span className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                    有效倍率 {formatMultiplier(data.group.effective_multiplier)} · 窗口{' '}
                    {data.params.window_mode === 'full_days'
                      ? `${data.params.effective_lookback_days} 完整自然日`
                      : `滚动回退 (${data.params.effective_lookback_days} 天)`}{' '}
                    ({data.params.timezone})
                    {lastCalculatedAt ? ` · 测算于 ${formatHms(lastCalculatedAt)}` : ''}
                  </span>
                )}
              </div>
            </div>

            {/* Error State */}
            {errorMsg && (
              <div className="rounded-xl border border-[var(--sem-red)]/40 bg-[var(--sem-red-bg)] px-4 py-3 text-[13px] text-[var(--sem-red)] flex items-center justify-between gap-3">
                <span>测算失败：{errorMsg}</span>
                <button
                  type="button"
                  onClick={triggerManualRecalc}
                  className="underline text-[12px] cursor-pointer shrink-0"
                >
                  重试
                </button>
              </div>
            )}

            {/* Loading Skeleton */}
            {loading && !data && (
              <div className="py-10 text-center text-[13px] text-[var(--text-secondary)]">
                正在聚合最近 {lookbackDays} 天分组消耗并求解最优 1d / 7d 配额…
              </div>
            )}

            {/* Main Results */}
            {data && (
              <div className={`flex flex-col gap-4 transition-opacity ${loading ? 'opacity-60' : ''}`}>
                {/* KPI Cards */}
                <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
                  <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] p-3.5">
                    <div className="text-[11px] text-[var(--text-tertiary)]">推荐统一 1d 日限额</div>
                    <div className="text-[22px] font-semibold font-mono-num mt-1 text-[var(--brand-primary)]">
                      {data.recommendation.recommended_1d != null
                        ? formatQuotaUsd(data.recommendation.recommended_1d)
                        : '—'}
                    </div>
                    <div className="text-[11px] font-mono-num text-[var(--text-secondary)] mt-1">
                      {data.recommendation.recommended_1d != null
                        ? `约占 7d 的 ${formatPct(data.recommendation.daily_to_weekly_ratio, 0)} · 均分 ${formatQuotaUsd(data.recommendation.fair_share_1d)}`
                        : '暂无可分配额度'}
                    </div>
                  </div>

                  <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] p-3.5">
                    <div className="text-[11px] text-[var(--text-tertiary)]">推荐统一 7d 周限额</div>
                    <div className="text-[22px] font-semibold font-mono-num mt-1 text-[var(--brand-primary)]">
                      {data.recommendation.recommended_7d != null
                        ? formatQuotaUsd(data.recommendation.recommended_7d)
                        : '—'}
                    </div>
                    <div className="text-[11px] font-mono-num text-[var(--text-secondary)] mt-1">
                      {data.recommendation.recommended_7d != null
                        ? `保守均分 ${formatQuotaUsd(data.recommendation.fair_share_7d)} 的 ${data.recommendation.oversubscription_factor_7d.toFixed(2)}×`
                        : '暂无可分配额度'}
                    </div>
                  </div>

                  <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] p-3.5">
                    <div className="text-[11px] text-[var(--text-tertiary)]">
                      号池 7d 净可分配容量{data.pool.manual_override_used ? '（已覆写）' : ''}
                    </div>
                    <div className="text-[20px] font-semibold font-mono-num mt-1">
                      {formatUsd(data.pool.net_allocatable_7d)}
                    </div>
                    <div className="text-[11px] font-mono-num text-[var(--text-secondary)] mt-1">
                      总可用 {formatUsd(data.pool.effective_capacity_7d)} · 观测 {data.pool.observed_accounts}/
                      {data.pool.healthy_accounts} 号
                    </div>
                  </div>

                  <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] p-3.5">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-[11px] text-[var(--text-tertiary)]">等效满载人数</span>
                      <span
                        className={`px-1.5 py-0.5 rounded-full text-[10px] font-medium ${(CONFIDENCE_META[data.recommendation.confidence] ?? CONFIDENCE_META.low).cls}`}
                      >
                        {(CONFIDENCE_META[data.recommendation.confidence] ?? CONFIDENCE_META.low).label}
                      </span>
                    </div>
                    <div className="text-[20px] font-semibold font-mono-num mt-1">
                      {data.recommendation.effective_active_users_7d.toFixed(2)}{' '}
                      <span className="text-[12px] font-normal text-[var(--text-tertiary)]">
                        / {data.simulation.target_user_count} 人
                      </span>
                    </div>
                    <div className="text-[11px] font-mono-num text-[var(--text-secondary)] mt-1">
                      有消费 {data.simulation.active_user_count} 人 · 曾触顶 {data.simulation.hit_current_limit_count} 人
                    </div>
                  </div>
                </div>

                {/* Utilization Comparison Bars + Background Cost Transparency */}
                <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface)] p-3.5 flex flex-col gap-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="text-[12px] font-semibold">号池 7d 利用率对比（含两阶段跨周回测）</span>
                    <span className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                      超管背景 {formatUsd(data.pool.admin_background_7d)}/周
                      {toNum(data.pool.skipped_customized_background_7d) > 0
                        ? ` · 跳过定制背景 ${formatUsd(data.pool.skipped_customized_background_7d)}/周`
                        : ''}
                      {toNum(data.pool.other_historical_7d) > 0
                        ? ` · 历史离队/其他消耗 ${formatUsd(data.pool.other_historical_7d)}/周（不扣减）`
                        : ''}
                    </span>
                  </div>
                  <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
                    {utilBars.map((b) => {
                      const pctVal = b.val != null && Number.isFinite(b.val) ? b.val : null;
                      const widthPct = pctVal != null ? Math.min(100, Math.max(0, pctVal * 100)) : 0;
                      return (
                        <div key={b.label} className="flex flex-col gap-1">
                          <div className="flex items-center justify-between text-[11px]">
                            <span className="text-[var(--text-secondary)]">{b.label}</span>
                            <span className="font-mono-num font-medium">
                              {pctVal != null ? formatPct(pctVal, 1) : '—'}
                            </span>
                          </div>
                          <div className="h-1.5 rounded-full bg-[var(--bg-surface-alt)] overflow-hidden">
                            <div
                              className={`h-full rounded-full transition-[width] duration-300 ease-out ${b.cls}`}
                              style={{ width: `${widthPct}%` }}
                            />
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </div>

                {/* Warnings & Disabled Group Notice */}
                {(data.group.status !== 'active' || data.recommendation.warnings.length > 0) && (
                  <div className="rounded-xl border border-[var(--sem-amber)]/40 bg-[var(--sem-amber-bg)] px-3.5 py-2.5 flex flex-col gap-1 text-[12px] text-[var(--sem-amber)]">
                    {data.group.status !== 'active' && (
                      <div className="flex items-start gap-2">
                        <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
                        <span>当前路由分组处于已停用状态，仅支持只读测算预览，不可执行批量下发。</span>
                      </div>
                    )}
                    {data.recommendation.warnings.map((w, idx) => (
                      <div key={idx} className="flex items-start gap-2">
                        <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
                        <span>{w}</span>
                      </div>
                    ))}
                  </div>
                )}

                {/* Detail Tabs (WAI-ARIA compliant per S9) */}
                <div className="flex flex-col gap-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <div
                      role="tablist"
                      aria-label="配额测算明细视图"
                      className="inline-flex items-center rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)] overflow-x-auto whitespace-nowrap"
                    >
                      <button
                        ref={usersTabRef}
                        type="button"
                        role="tab"
                        id="quota-planner-tab-users"
                        tabIndex={detailTab === 'users' ? 0 : -1}
                        aria-selected={detailTab === 'users'}
                        aria-controls={detailTab === 'users' ? 'quota-planner-panel-users' : undefined}
                        onClick={() => setDetailTab('users')}
                        onKeyDown={handleTabKeyDown}
                        className={`px-3 py-1 rounded-full text-[12px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 cursor-pointer transition-colors ${
                          detailTab === 'users'
                            ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                        }`}
                      >
                        <Users className="w-3.5 h-3.5" />
                        <span>成员消耗与模拟 ({data.simulation.users.length})</span>
                      </button>
                      <button
                        ref={accountsTabRef}
                        type="button"
                        role="tab"
                        id="quota-planner-tab-accounts"
                        tabIndex={detailTab === 'accounts' ? 0 : -1}
                        aria-selected={detailTab === 'accounts'}
                        aria-controls={
                          detailTab === 'accounts' ? 'quota-planner-panel-accounts' : undefined
                        }
                        onClick={() => setDetailTab('accounts')}
                        onKeyDown={handleTabKeyDown}
                        className={`px-3 py-1 rounded-full text-[12px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 cursor-pointer transition-colors ${
                          detailTab === 'accounts'
                            ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                        }`}
                      >
                        <Server className="w-3.5 h-3.5" />
                        <span>号池容量拆解 ({data.pool.accounts.length})</span>
                      </button>
                    </div>
                    {detailTab === 'users' && data.simulation.capped_user_count > 0 && (
                      <span className="text-[11px] text-[var(--sem-amber)]">
                        历史回测有 {data.simulation.capped_user_count} 人将触发温和削峰
                      </span>
                    )}
                  </div>

                  {detailTab === 'users' ? (
                    <div
                      role="tabpanel"
                      id="quota-planner-panel-users"
                      aria-labelledby="quota-planner-tab-users"
                      className="rounded-xl border border-[var(--border-hairline)] overflow-x-auto max-h-60 overflow-y-auto"
                    >
                      <table
                        aria-label="绑定成员配额模拟列表"
                        className="w-full text-left border-collapse text-[12px]"
                      >
                        <thead>
                          <tr className="border-b border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 text-[11px] text-[var(--text-tertiary)]">
                            <th scope="col" className="py-2 px-3 font-medium">成员 / 团队</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">当前 1d / 7d</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">等效 7d / 日峰值</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">活跃权重</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">模拟标记</th>
                          </tr>
                        </thead>
                        <tbody className="divide-y divide-[var(--border-hairline)]">
                          {data.simulation.users.length === 0 ? (
                            <tr>
                              <td colSpan={5} className="py-6 text-center text-[var(--text-tertiary)]">
                                当前分组暂无绑定的活跃普通成员
                              </td>
                            </tr>
                          ) : (
                            data.simulation.users.map((u) => {
                              const badge = deltaDirectionBadge(u.delta_7d_direction);
                              return (
                                <tr key={u.user_id} className="hover:bg-[var(--bg-surface-hover)]">
                                  <td className="py-2 px-3">
                                    <div className="font-medium flex items-center gap-1.5">
                                      <span>{u.email}</span>
                                      {u.quota_customized && (
                                        <span className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                                          已定制
                                        </span>
                                      )}
                                    </div>
                                    <div className="text-[11px] text-[var(--text-tertiary)]">
                                      {u.team_name} · 活跃 {u.active_days} 天
                                    </div>
                                  </td>
                                  <td className="py-2 px-3 text-right font-mono-num whitespace-nowrap">
                                    {formatQuotaUsd(u.current_limit_1d)} / {formatQuotaUsd(u.current_limit_7d)}
                                  </td>
                                  <td className="py-2 px-3 text-right font-mono-num whitespace-nowrap">
                                    <div>{formatUsd(u.equivalent_7d_cost)}</div>
                                    <div className="text-[11px] text-[var(--text-tertiary)]">
                                      峰 {formatUsd(u.peak_daily_cost)}
                                    </div>
                                  </td>
                                  <td className="py-2 px-3 text-right font-mono-num">
                                    {u.included_in_allocation ? `${(u.effective_weight_7d * 100).toFixed(0)}%` : '—'}
                                  </td>
                                  <td className="py-2 px-3 text-right">
                                    <div className="inline-flex flex-wrap justify-end gap-1">
                                      <span className={`px-1.5 py-0.5 rounded-full text-[10px] ${badge.cls}`}>
                                        {badge.label}
                                      </span>
                                      {(u.hit_current_1d_limit || u.hit_current_7d_limit) && (
                                        <span className="px-1.5 py-0.5 rounded-full text-[10px] bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                                          曾触顶
                                        </span>
                                      )}
                                      {u.would_be_capped && (
                                        <span className="px-1.5 py-0.5 rounded-full text-[10px] bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]">
                                          温和削峰
                                        </span>
                                      )}
                                    </div>
                                  </td>
                                </tr>
                              );
                            })
                          )}
                        </tbody>
                      </table>
                    </div>
                  ) : (
                    <div
                      role="tabpanel"
                      id="quota-planner-panel-accounts"
                      aria-labelledby="quota-planner-tab-accounts"
                      className="rounded-xl border border-[var(--border-hairline)] overflow-x-auto max-h-60 overflow-y-auto"
                    >
                      <table
                        aria-label="号池账号容量拆解列表"
                        className="w-full text-left border-collapse text-[12px]"
                      >
                        <thead>
                          <tr className="border-b border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 text-[11px] text-[var(--text-tertiary)]">
                            <th scope="col" className="py-2 px-3 font-medium">账号 / 套餐</th>
                            <th scope="col" className="py-2 px-3 font-medium">状态</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">7d 已用 / 暂停线</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">本组份额</th>
                            <th scope="col" className="py-2 px-3 font-medium text-right">折算 7d 可用 / 来源</th>
                          </tr>
                        </thead>
                        <tbody className="divide-y divide-[var(--border-hairline)]">
                          {data.pool.accounts.length === 0 ? (
                            <tr>
                              <td colSpan={5} className="py-6 text-center text-[var(--text-tertiary)]">
                                当前分组尚未绑定上游 OpenAI 账号
                              </td>
                            </tr>
                          ) : (
                            data.pool.accounts.map((acc) => {
                              const src = SOURCE_LABELS[acc.estimation_source] ?? SOURCE_LABELS.unestimated;
                              const rawResetText = isFutureIso(acc.codex_7d_reset_at)
                                ? formatResetCountdown(acc.codex_7d_reset_at)
                                : '';
                              const resetText =
                                rawResetText && rawResetText !== '现在' ? rawResetText : '';
                              return (
                                <tr key={acc.account_id} className="hover:bg-[var(--bg-surface-hover)]">
                                  <td className="py-2 px-3">
                                    <div className="font-medium">{acc.name}</div>
                                    <div className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                                      {acc.plan_type || acc.auth_type}
                                      {resetText ? ` · ${resetText}后重置` : ''}
                                    </div>
                                  </td>
                                  <td className="py-2 px-3">
                                    <AccountStatusBadge status={acc.runtime_status} />
                                  </td>
                                  <td className="py-2 px-3 text-right font-mono-num whitespace-nowrap">
                                    {acc.usage_7d_percent != null
                                      ? `${acc.usage_7d_percent.toFixed(1)}%`
                                      : '—'}{' '}
                                    /{' '}
                                    {acc.effective_pause_7d_threshold > 0
                                      ? `${acc.effective_pause_7d_threshold}%`
                                      : '100%'}
                                  </td>
                                  <td className="py-2 px-3 text-right font-mono-num">
                                    {formatPct(acc.group_share, 0)}
                                  </td>
                                  <td className="py-2 px-3 text-right">
                                    <div className="font-mono-num font-medium">
                                      {formatUsd(acc.usable_capacity_7d)}
                                    </div>
                                    <span className={`inline-block mt-0.5 px-1.5 py-0.5 rounded-full text-[10px] ${src.tone}`}>
                                      {src.label}
                                    </span>
                                  </td>
                                </tr>
                              );
                            })
                          )}
                        </tbody>
                      </table>
                    </div>
                  )}
                </div>

                {/* Final Tuning & Team Sync Options */}
                <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/30 p-3.5 flex flex-col gap-3">
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                    <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                      最终下发 1d 日限额（USD，留空保持各成员原值）
                      <input
                        aria-label="最终下发1d限额"
                        type="number"
                        min="0.01"
                        step="any"
                        value={apply1d}
                        onChange={(e) => setApply1d(e.target.value)}
                        placeholder="留空不修改 1d 限额"
                        className="g-input text-[13px] font-mono-num bg-[var(--bg-surface)]"
                      />
                    </label>
                    <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                      最终下发 7d 周限额（USD，留空保持各成员原值）
                      <input
                        aria-label="最终下发7d限额"
                        type="number"
                        min="0.01"
                        step="any"
                        value={apply7d}
                        onChange={(e) => setApply7d(e.target.value)}
                        placeholder="留空不修改 7d 限额"
                        className="g-input text-[13px] font-mono-num bg-[var(--bg-surface)]"
                      />
                    </label>
                  </div>

                  {data.bound_teams.length > 0 && (
                    <div className="flex flex-col gap-1.5 text-[12px]">
                      <div className="flex items-center gap-2">
                        <Switch
                          checked={syncTeams}
                          onChange={setSyncTeams}
                          ariaLabel="同步更新关联团队默认 1d/7d 配额"
                        />
                        <span>
                          同步更新 {data.bound_teams.length} 个关联团队的默认 1d / 7d 配额（
                          {data.bound_teams
                            .map((t) => `${t.name}${t.is_multi_group ? ' [多分组]' : ''}`)
                            .join('、')}
                          ）
                        </span>
                      </div>
                      {syncTeams && multiGroupTeams.length > 0 && (
                        <div className="text-[11px] text-[var(--sem-amber)] pl-11">
                          注意：{multiGroupTeams.map((t) => t.name).join('、')} 同时绑定了多个活跃分组，同步后会影响该团队新成员入队的默认 1d/7d 配额。
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </div>
            )}
          </div>
        )}
      </ModalDialog>

      <ConfirmDialog
        open={confirmOpen}
        title="确认批量应用分组 1d / 7d 配额"
        description={confirmDescription}
        confirmLabel="确认应用"
        busy={applying}
        onCancel={() => setConfirmOpen(false)}
        onConfirm={handleConfirmApply}
      />
    </>
  );
}
