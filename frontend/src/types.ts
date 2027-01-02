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
  must_change_password?: boolean;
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

export interface RuntimeSettingsResponse {
  registration?: {
    enabled?: boolean;
    allowed_email_domains?: string[];
  };
  scheduler?: {
    weighted_enabled?: boolean;
    weight_priority?: number;
    weight_load?: number;
    weight_queue?: number;
    weight_error_rate?: number;
    weight_ttft?: number;
    weight_reset?: number;
    weight_quota_headroom?: number;
    weight_upstream_cost?: number;
    lb_top_k?: number;
    sticky_session_ttl_seconds?: number;
    sticky_session_max_waiting?: number;
    sticky_session_wait_timeout_seconds?: number;
    sticky_escape_enabled?: boolean;
    sticky_escape_ttft_ms?: number;
    sticky_escape_error_rate?: number;
    response_id_ttl_seconds?: number;
    adaptive_concurrency_enabled?: boolean;
  };
  quota_auto_pause?: {
    default_threshold_5h?: number;
    default_threshold_7d?: number;
    stale_snapshot_seconds?: number;
  };
  codex_client?: {
    enforce_allowed_clients?: boolean;
    enforce_codex_cli_only?: boolean;
    default_fingerprint_mode?: 'off' | 'device' | 'session' | 'full' | string;
    allow_app_server_clients?: boolean;
    canonical_client_version?: string;
    canonical_originator?: string;
    compact_fallback_model?: string;
    first_output_timeout_seconds?: number;
    high_reasoning_first_output_timeout_seconds?: number;
    ws_ingress_max_conns_multiplier?: number;
  };
  cooldowns?: {
    reachability_cooldown_seconds?: number;
    proxy_auth_cooldown_seconds?: number;
    rate_limit_429_default_seconds?: number;
    overload_529_default_seconds?: number;
    retry_after_max_seconds?: number;
    h2_fallback_error_threshold?: number;
    h2_fallback_window_seconds?: number;
    h2_fallback_ttl_seconds?: number;
  };
  models_cache?: {
    ttl_seconds?: number;
    stale_while_revalidate_seconds?: number;
    min_codex_models?: number;
    min_visible_codex_models?: number;
  };
  curated_monitor_models?: string[];
  public_status_enabled?: boolean;
  site_name?: string;
  log_level?: 'trace' | 'debug' | 'info' | 'warn' | 'error' | string;
}

export interface ChannelMonitorSlot {
  ts: string;
  state: 'active' | 'ok' | 'empty' | 'gap' | string;
  score: number | null;
  requests: number;
  errors: number;
  success_rate: number;
  ttft_p50_ms: number | null;
  ttft_avg_ms?: number | null;
}

export type ChannelTimelineSlot = ChannelMonitorSlot;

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
  key?: string | null;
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
  status?: 'active' | 'disabled';
  join_policy: string;
  has_join_code?: boolean;
  inherit_default_quota_on_open_join?: boolean;
  default_quota_5h?: string | null;
  default_quota_1d?: string | null;
  default_quota_7d?: string | null;
  default_quota_total?: string | null;
  default_concurrency?: number;
  default_rpm_limit?: number | null;
  default_group_id?: number | null;
  default_group_name?: string | null;
  group_ids?: number[];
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
  | 'inactive_or_expired'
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
  default_fingerprint_mode?: 'off' | 'device' | 'session' | 'full';
  auto_pause_5h_threshold?: number | null;
  auto_pause_7d_threshold?: number | null;
  effective_pause_5h_threshold?: number;
  effective_pause_7d_threshold?: number;
  default_pause_5h_threshold?: number;
  default_pause_7d_threshold?: number;
  runtime_status: AccountRuntimeStatus;
  sort_tier: number;
  runtime_reason?: string | null;
  usage_5h_percent?: number | null;
  usage_7d_percent?: number | null;
  codex_5h_reset_at?: string | null;
  codex_7d_reset_at?: string | null;
  codex_usage_updated_at?: string | null;
  codex_credits?: number | null;
  codex_credits_has_credits?: boolean | null;
  codex_credits_unlimited?: boolean | null;
  codex_reset_credits_count?: number | null;
  codex_reset_credits_next_expires_at?: string | null;
  codex_reset_credits_updated_at?: string | null;
  priority: number;
  concurrency_active: number;
  concurrency: number;
  effective_concurrency?: number;
  health_metrics?: {
    rpm_1m: number;
    ttft_ms: number | null;
    error_rate: number;
    samples: number;
    overload_count: number;
    overload_streak: number;
    effective_concurrency: number;
    stream_timeout_10m?: number;
    forbidden_403_3h?: number;
  };
  rate_multiplier: string;
  proxy_id: number | null;
  proxy_name?: string | null;
  group_ids: number[];
  expires_at: string | null;
  rate_limit_reset_at?: string | null;
  overload_until?: string | null;
  temp_unschedulable_until?: string | null;
  auto_pause_on_expired?: boolean;
  error_message: string | null;
  local_usage?: {
    requests: number;
    total_tokens: number;
    real_tokens: number;
    cache_read_tokens: number;
    total_cost: string;
  };
  window_7d_usage?: {
    requests: number;
    total_tokens: number;
    real_tokens: number;
    cache_read_tokens: number;
    account_cost: string;
    actual_cost: string;
    total_cost: string;
    window_start?: string | null;
  };
}

export interface ModelAllowlistConfig {
  enabled: boolean;
  models: string[];
}

export interface GroupItem {
  id: number;
  name: string;
  description: string;
  status?: 'active' | 'disabled';
  sort_order?: number;
  rate_multiplier: string;
  peak_rate_enabled?: boolean;
  peak_start?: string | null;
  peak_end?: string | null;
  peak_rate_multiplier?: string;
  rpm_limit?: number | null;
  long_context_pricing_enabled?: boolean;
  model_allowlist?: ModelAllowlistConfig;
  allow_image_generation?: boolean;
  allow_alpha_search?: boolean;
  force_openai_fast?: boolean;
  force_openai_ultrafast?: boolean;
  free_openai_fast?: boolean;
  require_oauth_only?: boolean;
  account_count?: number;
  account_ids?: number[];
  created_at?: string;
}

export interface ProxyItem {
  id: number;
  name: string;
  protocol: string;
  host: string;
  port: number;
  username?: string | null;
  has_password?: boolean;
  status: string;
  max_accounts?: number;
  expires_at?: string | null;
  expiry_warn_days?: number;
  fallback_mode?: 'none' | 'proxy' | 'direct' | string;
  backup_proxy_id?: number | null;
  account_count?: number;
  over_capacity_warning?: boolean;
  last_exit_ip?: string | null;
  last_geo?: string | null;
  last_latency_ms?: number | null;
  last_quality_grade?: string | null;
  last_quality_score?: number | null;
  last_checked_at?: string | null;
  h1_fallback_remaining_secs?: number | null;
}

export interface AdminUserItem {
  id: number;
  email: string;
  username: string;
  role: GlobalRole;
  status: string;
  team_id: number | null;
  team_name: string | null;
  team_role: TeamRole | null;
  join_status: string | null;
  concurrency_limit: number;
  rpm_limit: number | null;
  quota_limit_5h: string | null;
  quota_limit_1d: string | null;
  quota_limit_7d: string | null;
  quota_limit_total: string | null;
  usage_5h: string | number;
  usage_1d: string | number;
  usage_7d: string | number;
  usage_total: string | number;
  notes: string;
  last_active_at: string | null;
  created_at: string;
}

export interface UsageLogItem {
  id: string;
  request_id: string;
  user_id?: number;
  user_email?: string | null;
  username?: string | null;
  team_id?: number | null;
  api_key_id: number;
  api_key_name?: string | null;
  account_id?: number;
  account_name?: string | null;
  group_id?: number;
  group_name?: string | null;
  model: string;
  endpoint: string;
  stream: boolean;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  total_tokens: number;
  actual_cost: string | number;
  duration_ms: number;
  first_token_ms: number | null;
  created_at: string;
}

export interface ErrorLogItem {
  id: string;
  request_id: string;
  user_id?: number | null;
  user_email?: string | null;
  username?: string | null;
  team_id?: number | null;
  team_name?: string | null;
  api_key_id?: number | null;
  api_key_name?: string | null;
  group_id?: number | null;
  group_name?: string | null;
  account_id?: number | null;
  account_name?: string | null;
  proxy_id?: number | null;
  proxy_name?: string | null;
  model: string | null;
  endpoint: string;
  status_code: number;
  upstream_status_code?: number | null;
  error_phase?: string;
  error_category?: string;
  category?: string;
  user_safe_message?: string;
  message?: string;
  internal_message?: string;
  duration_ms: number;
  client_ip?: string | null;
  user_agent?: string | null;
  cf_ray?: string | null;
  count_in_sla?: boolean;
  created_at: string;
}

export interface AuditLogItem {
  id: number;
  actor_user_id: number | null;
  actor_email: string;
  action: string;
  target_type: string;
  target_id: string | null;
  detail: unknown;
  client_ip: string | null;
  created_at: string;
}

export interface TeamMemberItem {
  user_id: number;
  email: string;
  username: string;
  role?: GlobalRole;
  status: string;
  team_role: TeamRole;
  join_status: string;
  concurrency_limit: number | null;
  rpm_limit?: number | null;
  quota_limit_5h: string | null;
  quota_limit_1d: string | null;
  quota_limit_7d: string | null;
  quota_limit_total?: string | number | null;
  usage_5h: string | number;
  usage_1d: string | number;
  usage_7d: string | number;
  usage_total: string | number;
  key_count: number;
  last_active_at: string | null;
  joined_at: string;
}

export interface TeamOverviewResponse {
  team: {
    id: number;
    name: string;
    slug: string;
    description: string;
    join_policy: string;
  };
  readonly: boolean;
  member_count: number;
  last_24h: {
    requests: number;
    errors: number;
    total_tokens: number;
    real_tokens: number;
    actual_cost: string;
  };
}

export type QuotaPlannerStrategy = 'conservative' | 'balanced' | 'aggressive';

export type CapacityEstimationSource =
  | 'observed_7d'
  | 'plan_median'
  | 'unestimated'
  | 'inactive_excluded';

export interface GroupQuotaAccountBreakdown {
  account_id: number;
  name: string;
  auth_type: string;
  plan_type: string | null;
  runtime_status: AccountRuntimeStatus;
  usage_7d_percent: number | null;
  effective_pause_7d_threshold: number;
  group_share: number;
  window_total_cost: string;
  estimated_raw_full_7d: string | null;
  usable_capacity_7d: string;
  estimation_source: CapacityEstimationSource;
  codex_7d_reset_at: string | null;
}

export interface GroupQuotaUserSimulation {
  user_id: number;
  email: string;
  username: string;
  team_id: number;
  team_name: string;
  current_limit_1d: string | null;
  current_limit_7d: string | null;
  quota_customized: boolean;
  included_in_allocation: boolean;
  history_cost_nd: string;
  equivalent_7d_cost: string;
  active_days: number;
  peak_daily_cost: string;
  effective_weight_7d: number;
  hit_current_1d_limit: boolean;
  hit_current_7d_limit: boolean;
  simulated_cost_nd: string;
  would_be_capped: boolean;
  delta_7d_direction:
    | 'increase'
    | 'decrease'
    | 'unchanged'
    | 'from_unlimited'
    | 'skipped_customized'
    | 'none';
}

export interface GroupQuotaBoundTeam {
  id: number;
  name: string;
  default_quota_1d: string | null;
  default_quota_7d: string | null;
  is_multi_group: boolean;
  member_count: number;
}

export interface GroupQuotaRecommendationResponse {
  group: {
    id: number;
    name: string;
    status: 'active' | 'disabled' | string;
    rate_multiplier: string;
    peak_rate_enabled: boolean;
    require_oauth_only: boolean;
    effective_multiplier: number;
  };
  params: {
    lookback_days: number;
    effective_lookback_days: number;
    strategy: QuotaPlannerStrategy;
    target_utilization: number;
    wake_up_prior: number;
    max_oversubscription: number;
    skip_customized_users: boolean;
    timezone: string;
    window_mode: 'full_days' | 'rolling_fallback';
    window_start: string;
    window_end: string;
  };
  pool: {
    estimated_capacity_7d: string;
    effective_capacity_7d: string;
    manual_override_used: boolean;
    admin_background_7d: string;
    admin_background_1d: string;
    skipped_customized_background_7d: string;
    skipped_customized_background_1d: string;
    other_historical_7d: string;
    net_allocatable_7d: string;
    net_allocatable_1d: string;
    total_accounts: number;
    healthy_accounts: number;
    observed_accounts: number;
    median_imputed_accounts: number;
    unestimated_accounts: number;
    accounts: GroupQuotaAccountBreakdown[];
  };
  recommendation: {
    recommended_1d: string | null;
    recommended_7d: string | null;
    raw_1d: string | null;
    raw_7d: string | null;
    fair_share_1d: string | null;
    fair_share_7d: string | null;
    oversubscription_factor_7d: number;
    effective_active_users_7d: number;
    effective_active_users_1d: number;
    daily_to_weekly_ratio: number;
    confidence: 'high' | 'medium' | 'low';
    warnings: string[];
  };
  simulation: {
    bound_user_count: number;
    target_user_count: number;
    active_user_count: number;
    customized_user_count: number;
    hist_weekly_cost: string;
    hist_pool_utilization: number | null;
    fair_share_simulated_utilization: number | null;
    recommended_backtest_utilization: number | null;
    recommended_theoretical_utilization: number | null;
    capped_user_count: number;
    hit_current_limit_count: number;
    users: GroupQuotaUserSimulation[];
  };
  bound_teams: GroupQuotaBoundTeam[];
}

export interface ApplyGroupQuotaResponse {
  applied: boolean;
  updated_user_count: number;
  skipped_customized_count: number;
  updated_team_count: number;
  quota_limit_1d: string | null;
  quota_limit_7d: string | null;
}
