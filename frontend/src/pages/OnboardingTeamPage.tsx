import { useEffect, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CheckCircle2, Clock, RefreshCw, Users } from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { useToast } from '../components/ToastProvider';
import type { TeamItem, UserProfile } from '../types';

interface OnboardingTeamPageProps {
  user: UserProfile;
  onJoined: (profile?: UserProfile, reqToken?: string | null) => void | Promise<void>;
  onCheckApproval?: () => void | Promise<void>;
}

export function OnboardingTeamPage({
  user,
  onJoined,
  onCheckApproval,
}: OnboardingTeamPageProps) {
  const toast = useToast();
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [joinCode, setJoinCode] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [checkingStatus, setCheckingStatus] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const submittingRef = useRef(false);
  const checkingStatusRef = useRef(false);
  const abortRef = useRef<AbortController | null>(null);
  const onCheckApprovalRef = useRef<() => void | Promise<void>>(onCheckApproval ?? onJoined);
  onCheckApprovalRef.current = onCheckApproval ?? onJoined;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      abortRef.current?.abort();
    };
  }, []);

  const isPending = user.team?.join_status === 'pending';

  // Periodically check approval status while pending (pauses in background tabs, stable timer ref, R2-169, FE-09)
  useEffect(() => {
    if (!isPending || !getStoredToken()) return;
    const timer = setInterval(() => {
      if (
        document.visibilityState !== 'hidden' &&
        !submittingRef.current &&
        mountedRef.current
      ) {
        void onCheckApprovalRef.current();
      }
    }, 15_000);
    return () => clearInterval(timer);
  }, [isPending]);

  const { data: teams = [], isLoading, isError, error: loadError, refetch } = useQuery<TeamItem[]>({
    queryKey: ['joinable-teams'],
    queryFn: async ({ signal }) => {
      const res = await apiFetch<{ teams: TeamItem[] }>('/api/v1/teams/joinable', { signal });
      return res.teams ?? [];
    },
    enabled: Boolean(getStoredToken()),
  });

  const handleCheckApproval = async () => {
    if (checkingStatusRef.current) return;
    checkingStatusRef.current = true;
    setCheckingStatus(true);
    try {
      await onCheckApprovalRef.current();
    } finally {
      checkingStatusRef.current = false;
      if (mountedRef.current) setCheckingStatus(false);
    }
  };

  const handleJoin = async (team: TeamItem) => {
    if (submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setError(null);
    const reqToken = getStoredToken();
    abortRef.current?.abort();
    const ctrl = new AbortController();
    abortRef.current = ctrl;
    try {
      const res = await apiFetch<{ join_status: string; user?: UserProfile }>('/api/v1/me/join-team', {
        method: 'POST',
        signal: ctrl.signal,
        body: JSON.stringify({
          team_id: team.id,
          join_code: team.join_policy === 'join_code' ? joinCode.trim() : undefined,
        }),
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      if (res.join_status === 'active') {
        toast.success(`已成功加入团队「${team.name}」`);
      } else {
        toast.success(`已提交「${team.name}」入队申请，请等待管理员审批`);
      }
      await onJoined(res.user, reqToken);
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted || getStoredToken() !== reqToken) return;
      setError(err instanceof Error ? err.message : '加入团队失败');
    } finally {
      if (abortRef.current === ctrl) {
        submittingRef.current = false;
        if (mountedRef.current) setSubmitting(false);
        abortRef.current = null;
      }
    }
  };

  return (
    <div className="max-w-3xl mx-auto flex flex-col gap-5 pt-4">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">选择加入您的团队</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-1">
          在加入团队并通过审核前，您可以查看公共通道状态，但暂不可创建 API Key。
        </p>
      </div>

      {isPending && (
        <div
          role="status"
          className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] p-4 flex flex-wrap items-center justify-between gap-3 text-[13px]"
        >
          <div className="flex items-center gap-3 flex-1 min-w-0">
            <Clock className="w-5 h-5 shrink-0" />
            <div>
              您的入队申请正在等待管理员审批（团队：{user.team?.team_name}）。页面每 15 秒自动检测审批结果，您也可以在下方改选其他「开放加入」团队立即生效。
            </div>
          </div>
          <button
            type="button"
            disabled={checkingStatus}
            onClick={() => void handleCheckApproval()}
            className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1.5 cursor-pointer shrink-0 disabled:opacity-50"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${checkingStatus ? 'animate-spin' : ''}`} />
            刷新审批状态
          </button>
        </div>
      )}

      {error && (
        <div role="alert" className="rounded-xl bg-[var(--sem-red-bg)] text-[var(--sem-red)] px-4 py-2.5 text-[13px]">
          {error}
        </div>
      )}

      {isError ? (
        <div className="g-card p-8 flex flex-col items-center text-center gap-3">
          <div className="text-[15px] font-semibold text-[var(--text-primary)]">加载可选团队失败</div>
          <div className="text-[13px] text-[var(--text-secondary)]">
            {loadError instanceof Error ? loadError.message : '服务暂时不可达，请重试'}
          </div>
          <button
            type="button"
            onClick={() => void refetch()}
            className="g-btn-tonal px-4 py-1.5 text-[13px] cursor-pointer"
          >
            重试
          </button>
        </div>
      ) : isLoading ? (
        <div className="g-card p-8 text-center text-[13px] text-[var(--text-secondary)]">
          正在加载可选团队…
        </div>
      ) : teams.length === 0 ? (
        <div className="g-card p-8 text-center text-[13px] text-[var(--text-secondary)]">
          管理员尚未创建开放/可申请的团队，请联系管理员。
        </div>
      ) : (
        <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
          {teams.map((team) => {
            const active = selectedId === team.id;
            const isCurrentPending =
              user.team?.join_status === 'pending' && user.team.team_id === team.id;
            const hasOtherPending =
              user.team?.join_status === 'pending' && user.team.team_id !== team.id;
            return (
              <div
                key={team.id}
                className={`g-card p-5 flex flex-col justify-between gap-3 transition-all ${
                  active ? 'border-[var(--brand-primary)] ring-2 ring-[var(--brand-pill-bg)]' : ''
                }`}
              >
                <button
                  type="button"
                  aria-pressed={active}
                  onClick={() => {
                    if (selectedId !== team.id) {
                      setSelectedId(team.id);
                      setJoinCode('');
                      setError(null);
                    }
                  }}
                  className="text-left w-full cursor-pointer"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="font-semibold text-[15px] flex items-center gap-2 min-w-0">
                      <Users className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />
                      <span className="truncate">{team.name}</span>
                    </div>
                    <span className="text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] shrink-0">
                      {isCurrentPending
                        ? '已申请 · 待审批'
                        : team.join_policy === 'open'
                          ? '开放加入'
                          : team.join_policy === 'join_code'
                            ? '需邀请码'
                            : '需管理员审批'}
                    </span>
                  </div>
                  {team.description && (
                    <p className="text-[13px] text-[var(--text-secondary)] mt-1.5">
                      {team.description}
                    </p>
                  )}
                </button>

                {active && (
                  <div className="flex flex-col gap-2 pt-2 border-t border-[var(--border-hairline)]">
                    {team.join_policy === 'join_code' && !isCurrentPending && (
                      <input
                        type="text"
                        aria-label={`${team.name} 团队邀请码`}
                        value={joinCode}
                        onChange={(e) => setJoinCode(e.target.value)}
                        placeholder="请输入团队邀请码"
                        className="g-input text-[13px]"
                      />
                    )}
                    <button
                      type="button"
                      disabled={
                        submitting ||
                        isCurrentPending ||
                        (team.join_policy === 'join_code' && !joinCode.trim())
                      }
                      onClick={() => void handleJoin(team)}
                      className="g-btn-primary py-2 text-[13px] inline-flex items-center justify-center gap-1.5 cursor-pointer disabled:opacity-50"
                    >
                      <CheckCircle2 className="w-4 h-4" />
                      {isCurrentPending
                        ? '已提交申请，等待管理员审批'
                        : submitting
                          ? '提交中…'
                          : hasOtherPending
                            ? team.join_policy === 'approval'
                              ? '撤回原申请并改投此团队'
                              : '撤回原申请并立即加入'
                            : team.join_policy === 'approval'
                              ? '提交入队申请'
                              : '确认加入团队'}
                    </button>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
