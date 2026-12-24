import { useState, type FormEvent } from 'react';
import { Eye, EyeOff, KeyRound, Search, ShieldCheck } from 'lucide-react';
import { apiFetch } from '../api/client';
import { QuotaBar } from '../components/QuotaBar';
import type { QuotaWindow } from '../types';
import { formatCompactNumber, formatRelativeTime, parseLimit, toNum } from '../utils/format';

interface KeyLookupResult {
  key_name: string;
  masked_key: string;
  status: string;
  group_name: string;
  effective_rate_multiplier: string;
  user_quota: QuotaWindow;
  key_quota: QuotaWindow;
  usage: {
    today: { requests: number; total_tokens: number; actual_cost: string };
    total: { requests: number; total_tokens: number; actual_cost: string };
    average_duration_ms: number;
  };
  recent_errors: Array<{
    request_id: string;
    status_code: number;
    category: string;
    message: string;
    created_at: string;
  }>;
}

export function KeyLookupPage() {
  const [apiKey, setApiKey] = useState('');
  const [showKey, setShowKey] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<KeyLookupResult | null>(null);

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const trimmed = apiKey.trim();
    if (!trimmed) return;
    setLoading(true);
    setError(null);
    try {
      // Strictly POST body only — NEVER put API Key in URL query or localStorage!
      const data = await apiFetch<KeyLookupResult>('/api/v1/public/key-lookup', {
        method: 'POST',
        skipAuth: true,
        body: JSON.stringify({ api_key: trimmed }),
      });
      setResult(data);
    } catch (err) {
      setResult(null);
      setError(err instanceof Error ? err.message : '查询失败');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="max-w-3xl mx-auto flex flex-col gap-6">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">API Key 实时额度与错误自助查询</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-1">
          无需登录即可核验单个 Key 的 5h / 1d / 7d 消耗及最近错误。全程密码掩码，仅经 POST Body 传输，绝不写入 URL 或本地存储。
        </p>
      </div>

      <form onSubmit={handleSubmit} className="g-card p-5 flex flex-col gap-3">
        <label className="text-[12px] font-medium text-[var(--text-secondary)]">API Key</label>
        <div className="flex gap-2">
          <div className="relative flex-1">
            <KeyRound className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
            <input
              type={showKey ? 'text' : 'password'}
              autoComplete="off"
              spellCheck={false}
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              placeholder="输入您的 sk-... API Key"
              className="g-input w-full pl-9 pr-10 font-mono-num text-[13px]"
            />
            <button
              type="button"
              onClick={() => setShowKey((v) => !v)}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
              aria-label="切换显示"
            >
              {showKey ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
            </button>
          </div>
          <button
            type="submit"
            disabled={loading || !apiKey.trim()}
            className="g-btn-primary px-5 py-2 text-[13px] inline-flex items-center gap-1.5 disabled:opacity-50 cursor-pointer"
          >
            <Search className="w-4 h-4" />
            {loading ? '查询中…' : '查询'}
          </button>
        </div>
        {error && (
          <div className="text-[13px] text-[var(--sem-red)] bg-[var(--sem-red-bg)] px-3 py-2 rounded-lg">
            {error}
          </div>
        )}
      </form>

      {result && (
        <div className="flex flex-col gap-4">
          <div className="g-card p-5 flex flex-col gap-4">
            <div className="flex flex-wrap items-center justify-between gap-2 pb-3 border-b border-[var(--border-hairline)]">
              <div>
                <div className="text-[16px] font-semibold flex items-center gap-2">
                  <span>{result.key_name}</span>
                  <span className="font-mono-num text-[12px] px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                    {result.masked_key}
                  </span>
                </div>
                <div className="text-[12px] text-[var(--text-tertiary)] mt-0.5">
                  分组：{result.group_name}（倍率 {result.effective_rate_multiplier}x）· 今日请求：{formatCompactNumber(result.usage.today.requests)} · 累计请求：{formatCompactNumber(result.usage.total.requests)}
                </div>
              </div>
              <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-[12px] font-medium bg-[var(--sem-green-bg)] text-[var(--sem-green)]">
                <ShieldCheck className="w-3.5 h-3.5" />
                {result.status}
              </span>
            </div>

            <div className="grid grid-cols-1 md:grid-cols-2 gap-5">
              <div className="flex flex-col gap-2.5">
                <div className="text-[12px] font-semibold text-[var(--text-secondary)]">
                  用户维度总额度（核心管控）
                </div>
                <QuotaBar label="5h" used={toNum(result.user_quota.usage_5h)} limit={parseLimit(result.user_quota.limit_5h)} />
                <QuotaBar label="1d" used={toNum(result.user_quota.usage_1d)} limit={parseLimit(result.user_quota.limit_1d)} />
                <QuotaBar label="7d" used={toNum(result.user_quota.usage_7d)} limit={parseLimit(result.user_quota.limit_7d)} />
              </div>
              <div className="flex flex-col gap-2.5">
                <div className="text-[12px] font-semibold text-[var(--text-secondary)]">
                  当前 Key 子限额（可选）
                </div>
                <QuotaBar label="5h" used={toNum(result.key_quota.usage_5h)} limit={parseLimit(result.key_quota.limit_5h)} />
                <QuotaBar label="1d" used={toNum(result.key_quota.usage_1d)} limit={parseLimit(result.key_quota.limit_1d)} />
                <QuotaBar label="7d" used={toNum(result.key_quota.usage_7d)} limit={parseLimit(result.key_quota.limit_7d)} />
              </div>
            </div>
          </div>

          <div className="g-card p-5">
            <h2 className="text-[14px] font-semibold mb-3">近期错误诊断</h2>
            {result.recent_errors.length === 0 ? (
              <div className="text-[13px] text-[var(--text-secondary)]">最近无失败记录</div>
            ) : (
              <div className="divide-y divide-[var(--border-hairline)]">
                {result.recent_errors.map((err) => (
                  <div key={err.request_id} className="py-2.5 flex items-start justify-between gap-4 text-[13px]">
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <span className="font-mono-num text-[11px] px-1.5 py-0.5 rounded bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                          {err.status_code} · {err.category}
                        </span>
                        <span className="font-mono-num text-[11px] text-[var(--text-tertiary)] truncate">
                          {err.request_id}
                        </span>
                      </div>
                      <div className="text-[var(--text-primary)] mt-1">{err.message}</div>
                    </div>
                    <span className="text-[11px] text-[var(--text-tertiary)] shrink-0">
                      {formatRelativeTime(err.created_at)}
                    </span>
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
