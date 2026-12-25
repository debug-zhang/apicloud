import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CheckCircle2, Clock, Users } from 'lucide-react';
import { apiFetch } from '../api/client';
import { useToast } from '../components/ToastProvider';
import type { TeamItem, UserProfile } from '../types';

interface OnboardingTeamPageProps {
  user: UserProfile;
  onJoined: (profile?: UserProfile) => void;
}

export function OnboardingTeamPage({ user, onJoined }: OnboardingTeamPageProps) {
  const toast = useToast();
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [joinCode, setJoinCode] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const { data: teams = [], isLoading, isError, error: loadError, refetch } = useQuery<TeamItem[]>({
    queryKey: ['joinable-teams'],
    queryFn: async () => {
      const res = await apiFetch<{ teams: TeamItem[] }>('/api/v1/teams/joinable');
      return res.teams ?? [];
    },
  });

  const handleJoin = async (team: TeamItem) => {
    setSubmitting(true);
    setError(null);
    try {
      const res = await apiFetch<{ join_status: string; user?: UserProfile }>('/api/v1/me/join-team', {
        method: 'POST',
        body: JSON.stringify({
          team_id: team.id,
          join_code: team.join_policy === 'join_code' ? joinCode.trim() : undefined,
        }),
      });
      if (res.join_status === 'active') {
        toast.success(`已成功加入团队「${team.name}」`);
      } else {
        toast.success(`已提交「${team.name}」入队申请，请等待管理员审批`);
      }
      onJoined(res.user);
    } catch (err) {
      setError(err instanceof Error ? err.message : '加入团队失败');
    } finally {
      setSubmitting(false);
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

      {user.team?.join_status === 'pending' && (
        <div className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] p-4 flex items-center gap-3 text-[13px]">
          <Clock className="w-5 h-5 shrink-0" />
          <div>
            您的入队申请正在等待管理员审批（团队：{user.team.team_name}）。您也可以在下方改选其他「开放加入」的团队立即生效并创建 API Key。
          </div>
        </div>
      )}

      {error && (
        <div className="rounded-xl bg-[var(--sem-red-bg)] text-[var(--sem-red)] px-4 py-2.5 text-[13px]">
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
            onClick={() => refetch()}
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
                onClick={() => {
                  if (selectedId !== team.id) {
                    setSelectedId(team.id);
                    setJoinCode('');
                    setError(null);
                  }
                }}
                className={`g-card p-5 flex flex-col justify-between gap-3 cursor-pointer transition-all ${
                  active ? 'border-[var(--brand-primary)] ring-2 ring-[var(--brand-pill-bg)]' : ''
                }`}
              >
                <div>
                  <div className="flex items-center justify-between gap-2">
                    <div className="font-semibold text-[15px] flex items-center gap-2">
                      <Users className="w-4 h-4 text-[var(--brand-primary)]" />
                      {team.name}
                    </div>
                    <span className="text-[11px] px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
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
                </div>

                {active && (
                  <div className="flex flex-col gap-2 pt-2 border-t border-[var(--border-hairline)]">
                    {team.join_policy === 'join_code' && !isCurrentPending && (
                      <input
                        type="text"
                        value={joinCode}
                        onChange={(e) => setJoinCode(e.target.value)}
                        placeholder="请输入团队邀请码"
                        className="g-input text-[13px]"
                        onClick={(e) => e.stopPropagation()}
                      />
                    )}
                    <button
                      type="button"
                      disabled={
                        submitting ||
                        isCurrentPending ||
                        (team.join_policy === 'join_code' && !joinCode.trim())
                      }
                      onClick={(e) => {
                        e.stopPropagation();
                        handleJoin(team);
                      }}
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
