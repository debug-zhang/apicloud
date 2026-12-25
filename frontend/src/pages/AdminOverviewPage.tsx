import { useQuery } from '@tanstack/react-query';
import { Activity, AlertTriangle, DollarSign, KeyRound, Server, ShieldCheck, Users } from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { KpiCard } from '../components/KpiCard';
import { PageSkeleton } from '../components/PageSkeleton';
import { formatCompactNumber, formatDurationMs, formatUsd } from '../utils/format';

interface AdminOverviewData {
  counts: {
    users: number;
    teams: number;
    api_keys: number;
    groups: number;
    proxies: number;
    accounts_total: number;
    accounts_active: number;
    accounts_quota_paused: number;
    accounts_error: number;
  };
  last_24h: {
    requests: number;
    errors: number;
    total_tokens: number;
    real_tokens: number;
    actual_cost: string;
    avg_ttft_ms: number;
  };
  registration_domains_configured: boolean;
}

export function AdminOverviewPage({ onGoSettings }: { onGoSettings: () => void }) {
  const { data, isError, error, refetch } = useQuery<AdminOverviewData>({
    queryKey: ['admin-overview'],
    queryFn: () => apiFetch<AdminOverviewData>('/api/v1/admin/overview'),
    enabled: Boolean(getStoredToken()),
    refetchInterval: () => (getStoredToken() ? 30_000 : false),
    refetchIntervalInBackground: false,
  });

  if (isError && !data) {
    return (
      <div className="g-card p-8 flex flex-col items-center text-center gap-3">
        <div className="text-[15px] font-semibold text-[var(--text-primary)]">加载平台全局概览失败</div>
        <div className="text-[13px] text-[var(--text-secondary)]">
          {error instanceof Error ? error.message : '服务暂时不可达，请稍后重试'}
        </div>
        <button
          type="button"
          onClick={() => refetch()}
          className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
        >
          重试
        </button>
      </div>
    );
  }

  if (!data) {
    return <PageSkeleton cards={4} rows={3} />;
  }

  const { counts, last_24h } = data;

  return (
    <div className="flex flex-col gap-6">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">平台全局概览</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          实时掌握 OpenAI 号池健康水位、团队规模与 24 小时全站吞吐
        </p>
      </div>

      {!data.registration_domains_configured && (
        <div className="rounded-2xl border border-[var(--sem-amber)] bg-[var(--sem-amber-bg)] p-4 flex flex-wrap items-center justify-between gap-3 text-[13px] text-[var(--sem-amber)]">
          <div className="flex items-center gap-2">
            <AlertTriangle className="w-4 h-4 shrink-0" />
            <span>
              尚未配置企业邮箱注册域名白名单，当前自助注册处于安全关闭状态（Fail-Closed）。
            </span>
          </div>
          <button
            type="button"
            onClick={onGoSettings}
            className="g-btn-primary px-3.5 py-1 text-[12px] cursor-pointer"
          >
            前往配置注册域名
          </button>
        </div>
      )}

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
        <KpiCard
          label="OpenAI 账号池"
          value={`${counts.accounts_active} / ${counts.accounts_total}`}
          subtext={`配额暂停 ${counts.accounts_quota_paused} · 异常 ${counts.accounts_error}`}
          icon={<Server className="w-4 h-4" />}
          accent="green"
        />
        <KpiCard
          label="24h 总请求 / 错误"
          value={formatCompactNumber(last_24h.requests)}
          subtext={`错误 ${formatCompactNumber(last_24h.errors)} · 均值 TTFT ${formatDurationMs(last_24h.avg_ttft_ms)}`}
          icon={<Activity className="w-4 h-4" />}
          accent="blue"
        />
        <KpiCard
          label="24h 实扣额度"
          value={formatUsd(last_24h.actual_cost)}
          subtext={`Tokens ${formatCompactNumber(last_24h.total_tokens)}`}
          icon={<DollarSign className="w-4 h-4" />}
          accent="amber"
        />
        <KpiCard
          label="团队 / 用户 / API Key"
          value={`${counts.teams} / ${counts.users} / ${counts.api_keys}`}
          subtext={`路由池 ${counts.groups} · 出口代理 ${counts.proxies}`}
          icon={<Users className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
        <div className="g-card p-5 flex flex-col gap-2">
          <div className="flex items-center gap-2 text-[14px] font-semibold">
            <ShieldCheck className="w-4 h-4 text-[var(--sem-green)]" />
            架构合规与防穿透状态
          </div>
          <ul className="text-[13px] text-[var(--text-secondary)] space-y-1.5 list-disc pl-5">
            <li>严格只保留 OpenAI 协议（HTTP / SSE / WebSocket，仅放行 Codex CLI 与 OpenAI SDK）</li>
            <li>PostgreSQL 19 原生 UUIDv7 分区表 + Redis 8 原子 Lua 配额与 FIFO 粘性锁</li>
            <li>零资金流配额管控：1d（00:00–23:59）/ 7d（周一 00:00–周日 23:59）自然周期限额 + 管理员一键原子重置 ABA 围栏</li>
            <li>Team TL 严格只读隔离：后端零写接口，其他成员 Key 强制掩码，号池完全脱敏</li>
          </ul>
        </div>
        <div className="g-card p-5 flex flex-col gap-2">
          <div className="flex items-center gap-2 text-[14px] font-semibold">
            <KeyRound className="w-4 h-4 text-[var(--brand-primary)]" />
            快捷治理指引
          </div>
          <ul className="text-[13px] text-[var(--text-secondary)] space-y-1.5 list-disc pl-5">
            <li>在「系统设置与调度」中编辑允许自助注册的企业邮箱域名并持久化至数据库</li>
            <li>在「团队与 TL 管理」中创建团队、审批新成员并指定只读 Team TL</li>
            <li>在「OpenAI 账号池」中统一通过 OAuth PKCE 授权接入账号，修改代理前触发安全确认锁</li>
            <li>在「代理与出口 IP」中监控每条代理绑定账号数（超过 5 个自动高亮预警）</li>
          </ul>
        </div>
      </div>
    </div>
  );
}
