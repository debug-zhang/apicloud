import { useQuery } from '@tanstack/react-query';
import {
  Activity,
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  DollarSign,
  KeyRound,
  Network,
  RefreshCw,
  Server,
  Settings,
  ShieldCheck,
  Users,
} from 'lucide-react';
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
    avg_ttft_ms: number | null;
  };
  registration_domains_configured: boolean;
}

export function AdminOverviewPage({
  onNavigate,
}: {
  onNavigate: (route: string) => void;
}) {
  const { data, isError, error, isFetching, refetch } = useQuery<AdminOverviewData>({
    queryKey: ['admin-overview'],
    queryFn: ({ signal }) => apiFetch<AdminOverviewData>('/api/v1/admin/overview', { signal }),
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
          onClick={() => void refetch()}
          className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
        >
          重试
        </button>
      </div>
    );
  }

  if (!data) {
    return <PageSkeleton variant="dashboard" cards={4} rows={3} />;
  }

  const { counts, last_24h } = data;
  const hasColdStartGap =
    !data.registration_domains_configured ||
    counts.accounts_total === 0 ||
    counts.teams === 0;

  const quickActions = [
    {
      route: 'admin-settings',
      title: '系统设置与调度',
      desc: '配置允许自助注册的企业邮箱域名白名单、公共状态页开关与调度权重',
      icon: <Settings className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />,
      done: data.registration_domains_configured,
    },
    {
      route: 'admin-teams',
      title: '团队与 TL 管理',
      desc: '创建团队、配置入队策略与默认额度、审批新成员并指派只读 Team TL',
      icon: <Users className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />,
      done: counts.teams > 0,
    },
    {
      route: 'admin-accounts',
      title: 'OpenAI 账号池',
      desc: '通过 OAuth PKCE 授权接入账号，管理配额暂停线、指纹收敛与代理防呆锁',
      icon: <Server className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />,
      done: counts.accounts_total > 0,
    },
    {
      route: 'admin-proxies',
      title: '代理与出口 IP',
      desc: '监控每条静态代理绑定的账号密度（建议 ≤5），支持一键探测出口 IP 画像',
      icon: <Network className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />,
      done: counts.proxies > 0,
    },
  ];

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-[24px] font-semibold tracking-tight">平台全局概览</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-1">
            实时掌握 OpenAI 号池健康水位、团队规模与 24 小时全站吞吐
          </p>
        </div>
        <button
          type="button"
          onClick={() => void refetch()}
          className="g-btn-outline px-3.5 py-1.5 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${isFetching ? 'animate-spin' : ''}`} />
          刷新
        </button>
      </div>

      {isError && data && (
        <div
          role="alert"
          className="rounded-xl border border-[var(--sem-amber)] bg-[var(--sem-amber-bg)] px-4 py-2.5 text-[13px] text-[var(--sem-amber)] flex flex-wrap items-center justify-between gap-2"
        >
          <span className="inline-flex items-center gap-2">
            <AlertTriangle className="w-4 h-4 shrink-0" />
            最新轮询失败，当前展示最近一次缓存快照（{error instanceof Error ? error.message : '网络异常'}）
          </span>
          <button
            type="button"
            onClick={() => void refetch()}
            className="underline font-medium cursor-pointer shrink-0"
          >
            立即重试
          </button>
        </div>
      )}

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
            onClick={() => onNavigate('admin-settings')}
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
          subtext={`错误 ${formatCompactNumber(last_24h.errors)} · 均值 TTFT ${
            last_24h.requests > 0 ? formatDurationMs(last_24h.avg_ttft_ms) : '—'
          }`}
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
          value={`${formatCompactNumber(counts.teams)} / ${formatCompactNumber(counts.users)} / ${formatCompactNumber(counts.api_keys)}`}
          subtext={`路由池 ${counts.groups} · 出口代理 ${counts.proxies}`}
          icon={<Users className="w-4 h-4" />}
          accent="gray"
        />
      </div>

      {hasColdStartGap && (
        <div className="g-card p-5 flex flex-col gap-3">
          <div className="text-[14px] font-semibold">初始化部署检查清单</div>
          <div className="grid grid-cols-1 sm:grid-cols-3 gap-3 text-[12px]">
            <button
              type="button"
              onClick={() => onNavigate('admin-settings')}
              className="text-left rounded-xl border border-[var(--border-hairline)] p-3 hover:border-[var(--brand-primary)] transition-colors cursor-pointer flex items-center justify-between gap-2"
            >
              <span className="flex items-center gap-2">
                <CheckCircle2
                  className={`w-4 h-4 shrink-0 ${
                    data.registration_domains_configured
                      ? 'text-[var(--sem-green)]'
                      : 'text-[var(--text-tertiary)]'
                  }`}
                />
                <span>1. 配置允许注册的企业邮箱域名</span>
              </span>
              <ArrowRight className="w-3.5 h-3.5 text-[var(--text-tertiary)] shrink-0" />
            </button>
            <button
              type="button"
              onClick={() => onNavigate('admin-accounts')}
              className="text-left rounded-xl border border-[var(--border-hairline)] p-3 hover:border-[var(--brand-primary)] transition-colors cursor-pointer flex items-center justify-between gap-2"
            >
              <span className="flex items-center gap-2">
                <CheckCircle2
                  className={`w-4 h-4 shrink-0 ${
                    counts.accounts_total > 0
                      ? 'text-[var(--sem-green)]'
                      : 'text-[var(--text-tertiary)]'
                  }`}
                />
                <span>2. 接入至少 1 个 OpenAI OAuth 账号</span>
              </span>
              <ArrowRight className="w-3.5 h-3.5 text-[var(--text-tertiary)] shrink-0" />
            </button>
            <button
              type="button"
              onClick={() => onNavigate('admin-teams')}
              className="text-left rounded-xl border border-[var(--border-hairline)] p-3 hover:border-[var(--brand-primary)] transition-colors cursor-pointer flex items-center justify-between gap-2"
            >
              <span className="flex items-center gap-2">
                <CheckCircle2
                  className={`w-4 h-4 shrink-0 ${
                    counts.teams > 0 ? 'text-[var(--sem-green)]' : 'text-[var(--text-tertiary)]'
                  }`}
                />
                <span>3. 创建团队并绑定默认路由池</span>
              </span>
              <ArrowRight className="w-3.5 h-3.5 text-[var(--text-tertiary)] shrink-0" />
            </button>
          </div>
        </div>
      )}

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div className="g-card p-5 flex flex-col gap-2">
          <div className="flex items-center gap-2 text-[14px] font-semibold">
            <ShieldCheck className="w-4 h-4 text-[var(--sem-green)]" />
            架构合规与防穿透状态
          </div>
          <ul className="text-[13px] text-[var(--text-secondary)] space-y-1.5 list-disc pl-5">
            <li>严格只保留 OpenAI 协议（HTTP / SSE / WebSocket，仅放行 Codex 官方客户端与 OpenAI SDK）</li>
            <li>PostgreSQL 19 原生 UUIDv7 分区表 + Redis 8 原子 Lua 配额与 FIFO 粘性锁</li>
            <li>零资金流配额管控：1d（00:00–23:59）/ 7d（周一 00:00–周日 23:59）自然周期限额 + 管理员一键原子重置 ABA 围栏</li>
            <li>Team TL 严格只读隔离：后端零写接口，其他成员 Key 强制掩码，号池完全脱敏</li>
          </ul>
        </div>

        <div className="g-card p-5 flex flex-col gap-3">
          <div className="flex items-center gap-2 text-[14px] font-semibold">
            <KeyRound className="w-4 h-4 text-[var(--brand-primary)]" />
            快捷治理入口
          </div>
          <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            {quickActions.map((item) => (
              <button
                key={item.route}
                type="button"
                onClick={() => onNavigate(item.route)}
                className="text-left rounded-2xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/55 hover:border-[var(--brand-primary)] hover:bg-[var(--bg-surface-hover)] hover:-translate-y-0.5 p-3.5 transition-[transform,border-color,background-color] duration-200 ease-out cursor-pointer flex flex-col gap-1.5"
              >
                <div className="flex items-center justify-between gap-2 text-[13px] font-medium text-[var(--text-primary)]">
                  <span className="inline-flex items-center gap-1.5">
                    {item.icon}
                    {item.title}
                  </span>
                  <ArrowRight className="w-3.5 h-3.5 text-[var(--text-tertiary)] shrink-0" />
                </div>
                <p className="text-[12px] text-[var(--text-secondary)] leading-relaxed">
                  {item.desc}
                </p>
              </button>
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}
