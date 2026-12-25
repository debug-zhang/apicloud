export type GlobalRole = 'admin' | 'member';
export type TeamRole = 'member' | 'tl';

export interface QuotaWindow {
  limit_5h: string | null;
  limit_1d: string | null;
  limit_7d: string | null;
  limit_total?: string | null;
  usage_5h: string | number;
  usage_1d: string | number;
  usage_7d: string | number;
  usage_total?: string | number;
  window_5h_start?: string | null;
  window_1d_start?: string | null;
  window_7d_start?: string | null;
}

export interface TeamMembership {
  team_id: number;
  team_name: string;
  team_slug: string;
  team_role: TeamRole;
  join_status: string;
  default_group_id: number | null;
}

export interface UserProfile {
  id: number;
  email: string;
  username: string;
  role: GlobalRole;
  status: string;
  concurrency_limit: number;
  rpm_limit?: number | null;
  quota: QuotaWindow;
  team: TeamMembership | null;
  last_login_at?: string | null;
  created_at?: string;
}

export interface PublicSettings {
  site_name: string;
  public_status_enabled: boolean;
  registration_enabled: boolean;
  allowed_email_domains: string[];
  curated_monitor_models: string[];
}

export interface ChannelMonitorSlot {
  ts: string;
  state: 'ok' | 'empty' | 'gap' | string;
  score: number | null;
  requests: number;
  errors: number;
  success_rate: number;
  ttft_p50_ms: number | null;
  ttft_avg_ms?: number | null;
}

export interface ChannelMonitorResponse {
  range: string;
  observed_at: string;
  ttft_metric_kind?: 'percentile' | 'avg';
  kpis: {
    success_rate: number;
    error_rate: number;
    ttft_p50_ms: number | null;
    ttft_avg_ms?: number | null;
    tokens_per_sec: number;
    tpm: number;
    cache_rate: number;
    cache_read_tokens: number;
    rpm: number;
    request_count: number;
    success_count: number;
    error_count: number;
  };
  models: Array<{
    model: string;
    requests: number;
    success_count: number;
    error_count: number;
    success_rate: number;
    error_rate: number;
    ttft_p50_ms: number | null;
    ttft_p90_ms: number | null;
    ttft_avg_ms?: number | null;
    tokens_per_sec: number;
    cache_rate: number;
    cache_read_tokens: number;
    rpm: number;
    timeline: ChannelMonitorSlot[];
  }>;
  pricing: Array<{
    model: string;
    input_per_1m: number;
    output_per_1m: number;
    cache_read_per_1m: number;
    cache_write_per_1m: number;
  }>;
  errors?: Array<{
    model: string;
    category: string;
    status_code: number;
    count: number;
    message: string;
  }>;
}

export interface ApiKeyItem {
  id: number;
  name: string;
  masked_key: string;
  status: string;
  user_id?: number;
  user_email?: string;
  username?: string;
  team_id?: number | null;
  team_name?: string | null;
  group_id: number;
  group_name: string;
  rate_multiplier?: string;
  quota_limit: string | null;
  quota_used: string | number;
  rate_limit_5h: string | null;
  rate_limit_1d: string | null;
  rate_limit_7d: string | null;
  usage_5h: string | number;
  usage_1d: string | number;
  usage_7d: string | number;
  last_used_at: string | null;
  expires_at?: string | null;
  created_at: string;
}

export interface TeamItem {
  id: number;
  name: string;
  slug: string;
  description: string;
  status?: string;
  join_policy: string;
  has_join_code?: boolean;
  inherit_default_quota_on_open_join?: boolean;
  default_quota_5h?: string | null;
  default_quota_1d?: string | null;
  default_quota_7d?: string | null;
  default_quota_total?: string | null;
  default_concurrency?: number;
  default_group_id?: number | null;
  default_group_name?: string | null;
  member_count?: number;
  pending_count?: number;
  tl_count?: number;
  created_at?: string;
}

export type AccountRuntimeStatus =
  | 'active'
  | 'quota_paused'
  | 'rate_limited'
  | 'overloaded'
  | 'temp_unschedulable'
  | 'error'
  | 'disabled'
  | 'paused'
  | 'schedulable_off'
  | string;

export interface AccountItem {
  id: number;
  name: string;
  email?: string | null;
  auth_type: string;
  plan_type?: string | null;
  status: string;
  schedulable: boolean;
  codex_cli_only?: boolean;
  codex_fingerprint_mode?: 'off' | 'device' | 'session' | 'full' | null;
  effective_fingerprint_mode?: 'off' | 'device' | 'session' | 'full';
  auto_pause_5h_threshold?: number | null;
  auto_pause_7d_threshold?: number | null;
  effective_pause_5h_threshold?: number;
  effective_pause_7d_threshold?: number;
  runtime_status: AccountRuntimeStatus;
  sort_tier: number;
  runtime_reason?: string | null;
  usage_5h_percent?: number | null;
  usage_7d_percent?: number | null;
  codex_5h_reset_at?: string | null;
  codex_7d_reset_at?: string | null;
  priority: number;
  concurrency_active: number;
  concurrency: number;
  effective_concurrency?: number;
  health_metrics?: {
    rpm_1m: number;
    ttft_ms: number;
    error_rate: number;
    samples: number;
    overload_count: number;
    overload_streak: number;
    effective_concurrency: number;
  };
  rate_multiplier: string;
  proxy_id: number | null;
  proxy_name?: string | null;
  group_ids: number[];
  expires_at: string | null;
  error_message: string | null;
  local_usage?: {
    requests: number;
    total_tokens: number;
    real_tokens: number;
    cache_read_tokens: number;
    total_cost: string;
  };
}

export interface GroupItem {
  id: number;
  name: string;
  description: string;
  rate_multiplier: string;
  status?: string;
  rpm_limit?: number | null;
  account_count?: number;
  account_ids?: number[];
}

export interface ProxyItem {
  id: number;
  name: string;
  protocol: string;
  host: string;
  port: number;
  username?: string | null;
  status: string;
  max_accounts?: number;
  account_count?: number;
  last_exit_ip?: string | null;
  last_geo?: string | null;
  last_latency_ms?: number | null;
  last_quality_grade?: string | null;
  last_quality_score?: number | null;
  last_checked_at?: string | null;
}
