import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import {
  Ban,
  Check,
  ChevronLeft,
  ChevronRight,
  Plus,
  RotateCcw,
  Search,
  Shield,
  Trash2,
  UserCheck,
  Users,
  X,
} from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { ModalDialog } from '../components/ModalDialog';
import { QuotaBar } from '../components/QuotaBar';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type { AdminUserItem, GroupItem, TeamItem } from '../types';
import { formatQuotaUsd, parseLimit, toNum } from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

const TEAMS_PAGE_SIZE = 20;
const USERS_PAGE_SIZE = 25;

function parseOptionalQuota(raw: string, label: string): { ok: true; value: string | null } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (trimmed === '') return { ok: true, value: null };
  const n = Number(trimmed);
  if (!Number.isFinite(n) || n < 0 || n > 10_000_000) {
    return { ok: false, error: `${label} 需为 0 至 10,000,000 之间的合法数值（留空=不限，0=封禁）` };
  }
  return { ok: true, value: trimmed };
}

function parseConcurrency(raw: string, label: string): { ok: true; value: number } | { ok: false; error: string } {
  const n = Number(raw.trim());
  if (!Number.isInteger(n) || n < 1 || n > 500) {
    return { ok: false, error: `${label} 需为 1 至 500 之间的整数` };
  }
  return { ok: true, value: n };
}

interface ConfirmActionState {
  title: string;
  description: string;
  confirmLabel: string;
  danger?: boolean;
  onConfirm: () => Promise<void>;
}

function invalidateGovernanceQueries(qc: QueryClient) {
  void qc.invalidateQueries({ queryKey: ['admin-teams'] });
  void qc.invalidateQueries({ queryKey: ['admin-users'] });
  void qc.invalidateQueries({ queryKey: ['admin-keys'] });
  void qc.invalidateQueries({ queryKey: ['admin-overview'] });
  void qc.invalidateQueries({ queryKey: ['auth-me'] });
  void qc.invalidateQueries({ queryKey: ['joinable-teams'] });
}

function useConfirmAction(toast: ReturnType<typeof useToast>) {
  const [confirmState, setConfirmState] = useState<ConfirmActionState | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  const confirmBusyRef = useRef(false);

  const confirmDialogEl = (
    <ConfirmDialog
      open={Boolean(confirmState)}
      title={confirmState?.title ?? ''}
      description={confirmState?.description ?? ''}
      confirmLabel={confirmState?.confirmLabel ?? '确认'}
      danger={confirmState?.danger}
      busy={confirmBusy}
      onCancel={() => setConfirmState(null)}
      onConfirm={async () => {
        if (!confirmState || confirmBusyRef.current) return;
        confirmBusyRef.current = true;
        setConfirmBusy(true);
        try {
          await confirmState.onConfirm();
          setConfirmState(null);
        } catch (ex) {
          toast.error(ex);
        } finally {
          confirmBusyRef.current = false;
          setConfirmBusy(false);
        }
      }}
    />
  );

  return { setConfirmState, confirmDialogEl };
}

export function AdminTeamsUsersPage({ mode }: { mode: 'teams' | 'users' }) {
  return mode === 'teams' ? <AdminTeamsView /> : <AdminUsersView />;
}

function AdminTeamsView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());
  const { setConfirmState, confirmDialogEl } = useConfirmAction(toast);

  // Team creation state
  const [teamName, setTeamName] = useState('');
  const [joinPolicy, setJoinPolicy] = useState('approval');
  const [joinCode, setJoinCode] = useState('');
  const [default7d, setDefault7d] = useState('50');
  const [defaultGroupId, setDefaultGroupId] = useState('');
  const [creatingTeam, setCreatingTeam] = useState(false);
  const creatingTeamRef = useRef(false);
  const [err, setErr] = useState<string | null>(null);

  // Search / filter / pagination for Teams
  const [teamSearch, setTeamSearch] = useState('');
  const [teamPolicyFilter, setTeamPolicyFilter] = useState<string>('all');
  const [teamPage, setTeamPage] = useState(1);

  // Edit Team modal state
  const [editTeam, setEditTeam] = useState<TeamItem | null>(null);
  const [tName, setTName] = useState('');
  const [tDefaultGroupId, setTDefaultGroupId] = useState('');
  const [tGroupIds, setTGroupIds] = useState<number[]>([]);
  const [tQ5h, setTQ5h] = useState('');
  const [tQ1, setTQ1] = useState('');
  const [tQ7, setTQ7] = useState('');
  const [tQTotal, setTQTotal] = useState('');
  const [tConc, setTConc] = useState('5');
  const [tRpm, setTRpm] = useState('');
  const [tStatus, setTStatus] = useState<'active' | 'disabled'>('active');
  const [tJoinPolicy, setTJoinPolicy] = useState('approval');
  const [tJoinCode, setTJoinCode] = useState('');
  const [tSyncMembers, setTSyncMembers] = useState(false);
  const [tSaving, setTSaving] = useState(false);
  const tSavingRef = useRef(false);

  const invalidateGovernance = () => invalidateGovernanceQueries(qc);

  const {
    data: teams = [],
    isLoading: teamsLoading,
    isError: teamsError,
    error: teamsErrObj,
    refetch: refetchTeams,
  } = useQuery<TeamItem[]>({
    queryKey: ['admin-teams'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams', { signal })).teams ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const { data: groups = [], isLoading: groupsLoading } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  // Reset stale defaultGroupId when groups list changes so deleted group ID is never submitted (FE-07)
  useEffect(() => {
    if (!groupsLoading && defaultGroupId && !groups.some((g) => String(g.id) === defaultGroupId)) {
      setDefaultGroupId('');
    }
  }, [defaultGroupId, groups, groupsLoading]);

  // Filtered & paginated teams
  const filteredTeams = useMemo(() => {
    const q = teamSearch.trim().toLowerCase();
    return teams.filter((t) => {
      if (teamPolicyFilter === 'disabled' && t.status !== 'disabled') return false;
      if (
        teamPolicyFilter !== 'all' &&
        teamPolicyFilter !== 'disabled' &&
        t.join_policy !== teamPolicyFilter
      ) {
        return false;
      }
      if (!q) return true;
      return [t.name, t.default_group_name ?? '', t.description ?? '']
        .join(' ')
        .toLowerCase()
        .includes(q);
    });
  }, [teams, teamSearch, teamPolicyFilter]);

  const teamTotalPages = Math.max(1, Math.ceil(filteredTeams.length / TEAMS_PAGE_SIZE));
  useEffect(() => {
    if (teamPage > teamTotalPages) setTeamPage(teamTotalPages);
  }, [teamPage, teamTotalPages]);
  const pagedTeams = useMemo(
    () => filteredTeams.slice((teamPage - 1) * TEAMS_PAGE_SIZE, teamPage * TEAMS_PAGE_SIZE),
    [filteredTeams, teamPage],
  );

  const createTeam = async (e: FormEvent) => {
    e.preventDefault();
    if (creatingTeamRef.current) return;
    setErr(null);
    const trimmedName = teamName.trim();
    if (!trimmedName) {
      setErr('团队名称不能为空');
      return;
    }
    if (joinPolicy === 'join_code' && !joinCode.trim()) {
      setErr('选择「邀请码加入」策略时必须填写邀请码');
      return;
    }
    const q7Check = parseOptionalQuota(default7d, '默认 7d 周限额');
    if (!q7Check.ok) {
      setErr(q7Check.error);
      return;
    }
    creatingTeamRef.current = true;
    setCreatingTeam(true);
    try {
      const gid = defaultGroupId ? Number(defaultGroupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/teams', {
        method: 'POST',
        body: JSON.stringify({
          name: trimmedName,
          join_policy: joinPolicy,
          join_code: joinPolicy === 'join_code' ? joinCode.trim() : null,
          inherit_default_quota_on_open_join: true,
          default_quota_7d: q7Check.value,
          default_concurrency: 5,
          default_group_id: gid ?? null,
          group_ids: gid ? [gid] : [],
        }),
      });
      setTeamName('');
      setJoinCode('');
      invalidateGovernance();
      toast.success('团队创建成功');
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '创建团队失败');
    } finally {
      creatingTeamRef.current = false;
      setCreatingTeam(false);
    }
  };

  const openTeamQuotaModal = (t: TeamItem) => {
    setEditTeam(t);
    setTName(t.name);
    const defGid = t.default_group_id ? String(t.default_group_id) : '';
    setTDefaultGroupId(defGid);
    const initialGroupIds =
      t.group_ids && t.group_ids.length > 0
        ? t.group_ids
        : t.default_group_id
          ? [t.default_group_id]
          : [];
    setTGroupIds(initialGroupIds);
    setTQ5h(t.default_quota_5h != null && t.default_quota_5h !== '' ? String(Number(t.default_quota_5h)) : '');
    setTQ1(t.default_quota_1d != null && t.default_quota_1d !== '' ? String(Number(t.default_quota_1d)) : '');
    setTQ7(t.default_quota_7d != null && t.default_quota_7d !== '' ? String(Number(t.default_quota_7d)) : '');
    setTQTotal(t.default_quota_total != null && t.default_quota_total !== '' ? String(Number(t.default_quota_total)) : '');
    setTConc(String(t.default_concurrency ?? 5));
    setTRpm(t.default_rpm_limit != null ? String(t.default_rpm_limit) : '');
    setTStatus(t.status ?? 'active');
    setTJoinPolicy(t.join_policy);
    setTJoinCode('');
    setTSyncMembers(false);
  };

  const toggleTeamPool = (gid: number) => {
    setTGroupIds((prev) => {
      if (prev.includes(gid)) {
        const next = prev.filter((id) => id !== gid);
        if (tDefaultGroupId === String(gid)) {
          setTDefaultGroupId(next[0] ? String(next[0]) : '');
        }
        return next;
      }
      if (!tDefaultGroupId) setTDefaultGroupId(String(gid));
      return [...prev, gid];
    });
  };

  const saveTeamQuota = async (e: FormEvent) => {
    e.preventDefault();
    if (!editTeam || tSavingRef.current) return;
    const trimmedName = tName.trim();
    if (!trimmedName) {
      toast.error(new Error('团队名称不能为空'));
      return;
    }
    if (tJoinPolicy === 'join_code' && !tJoinCode.trim() && !editTeam.has_join_code) {
      toast.error(new Error('切换到「邀请码加入」策略时必须设置邀请码'));
      return;
    }
    const q5hCheck = parseOptionalQuota(tQ5h, '默认 5h 限额');
    const q1Check = parseOptionalQuota(tQ1, '默认 1d 日限额');
    const q7Check = parseOptionalQuota(tQ7, '默认 7d 周限额');
    const qTotCheck = parseOptionalQuota(tQTotal, '默认总限额');
    const concCheck = parseConcurrency(tConc, '默认并发上限');
    for (const c of [q5hCheck, q1Check, q7Check, qTotCheck, concCheck]) {
      if (!c.ok) {
        toast.error(new Error(c.error));
        return;
      }
    }
    let parsedRpm: number | null = null;
    if (tRpm.trim() !== '') {
      const n = Number(tRpm.trim());
      if (!Number.isInteger(n) || n < 1 || n > 100_000) {
        toast.error(new Error('默认 RPM 限流需为 1 至 100,000 的整数（留空不限）'));
        return;
      }
      parsedRpm = n;
    }

    const defGidNum = tDefaultGroupId ? Number(tDefaultGroupId) : null;
    const finalGroupIds =
      defGidNum && !tGroupIds.includes(defGidNum) ? [...tGroupIds, defGidNum] : tGroupIds;

    tSavingRef.current = true;
    setTSaving(true);
    try {
      const res = await apiFetch<{ synced_member_count?: number }>(`/api/v1/admin/teams/${editTeam.id}`, {
        method: 'PUT',
        body: JSON.stringify({
          name: trimmedName,
          status: tStatus,
          default_group_id: defGidNum,
          group_ids: finalGroupIds,
          join_policy: tJoinPolicy,
          join_code: tJoinPolicy === 'join_code' && tJoinCode.trim() ? tJoinCode.trim() : undefined,
          default_quota_5h: q5hCheck.ok ? q5hCheck.value : null,
          default_quota_1d: q1Check.ok ? q1Check.value : null,
          default_quota_7d: q7Check.ok ? q7Check.value : null,
          default_quota_total: qTotCheck.ok ? qTotCheck.value : null,
          default_concurrency: concCheck.ok ? concCheck.value : 5,
          default_rpm_limit: parsedRpm,
          sync_existing_members: tSyncMembers,
        }),
      });
      invalidateGovernance();
      const synced = res.synced_member_count ?? 0;
      toast.success(
        tSyncMembers
          ? `已更新团队「${trimmedName}」配置与默认额度，并同步至 ${synced} 名现有成员`
          : `已更新团队「${trimmedName}」配置与默认额度（仅影响新入队成员）`,
      );
      setEditTeam(null);
    } catch (ex) {
      toast.error(ex, '更新团队配置失败');
    } finally {
      tSavingRef.current = false;
      setTSaving(false);
    }
  };

  const deleteTeam = (id: number, name: string) => {
    setConfirmState({
      title: '删除团队',
      description: `确认删除团队「${name}」？删除后该团队成员需重新分配团队，其原团队专属 API Key 将自动停用。`,
      confirmLabel: '确认删除',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/teams/${id}`, { method: 'DELETE' });
        invalidateGovernance();
        toast.success(`已删除团队「${name}」`);
      },
    });
  };

  return (
    <div className="flex flex-col gap-6">
        <div>
          <h1 className="text-[24px] font-semibold tracking-tight">团队与 TL 管理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            创建团队、配置入队策略与多路由池权限；在用户列表中一键指派 TL（只读超管视角）
          </p>
        </div>

        <form onSubmit={createTeam} className="g-card p-5 grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            团队名称
            <input required maxLength={100} value={teamName} onChange={(e) => setTeamName(e.target.value)} placeholder="如 SRE 团队" className="g-input text-[13px]" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            入队策略
            <select value={joinPolicy} onChange={(e) => setJoinPolicy(e.target.value)} className="g-input text-[13px]">
              <option value="approval">需管理员审批</option>
              <option value="open">开放加入</option>
              <option value="join_code">邀请码加入</option>
              <option value="closed">关闭自助加入</option>
            </select>
          </label>
          {joinPolicy === 'join_code' && (
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              团队邀请码
              <input required value={joinCode} onChange={(e) => setJoinCode(e.target.value)} placeholder="设置团队入队邀请码" className="g-input text-[13px] font-mono-num" />
            </label>
          )}
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            默认路由池
            <select
              disabled={groupsLoading}
              value={defaultGroupId || (groups[0]?.id ? String(groups[0].id) : '')}
              onChange={(e) => setDefaultGroupId(e.target.value)}
              className="g-input text-[13px]"
            >
              {groups.length === 0 ? (
                <option value="">暂无可用路由池</option>
              ) : (
                groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name}
                  </option>
                ))
              )}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            新成员默认周限额 (USD / 7d)
            <input type="number" step="any" min="0" max="10000000" value={default7d} onChange={(e) => setDefault7d(e.target.value)} placeholder="如 50（留空不限）" className="g-input text-[13px] font-mono-num" />
          </label>
          <button type="submit" disabled={creatingTeam} className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer justify-center whitespace-nowrap disabled:opacity-50">
            <Plus className="w-4 h-4" /> {creatingTeam ? '创建中…' : '新建团队'}
          </button>
          {err && <div role="alert" className="sm:col-span-2 lg:col-span-5 text-[13px] text-[var(--sem-red)]">{err}</div>}
        </form>

        {/* Teams search & filter */}
        <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
          <div className="relative flex-1 min-w-[200px]">
            <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
            <input
              value={teamSearch}
              onChange={(e) => { setTeamSearch(e.target.value); setTeamPage(1); }}
              placeholder="搜索团队名称或默认路由池…"
              className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
            />
            {teamSearch && (
              <button
                type="button"
                aria-label="清空团队搜索"
                onClick={() => { setTeamSearch(''); setTeamPage(1); }}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            )}
          </div>
          <select
            aria-label="按入队策略筛选团队"
            value={teamPolicyFilter}
            onChange={(e) => { setTeamPolicyFilter(e.target.value); setTeamPage(1); }}
            className="g-input py-1.5 px-3 text-[13px]"
          >
            <option value="all">全部策略</option>
            <option value="approval">需审批</option>
            <option value="open">开放加入</option>
            <option value="join_code">邀请码</option>
            <option value="closed">已关闭</option>
            <option value="disabled">已停用团队</option>
          </select>
          <span className="text-[12px] font-mono-num text-[var(--text-tertiary)] ml-auto">
            {filteredTeams.length} / {teams.length} 个团队
          </span>
        </div>

        <div className="g-card overflow-x-auto">
          <table aria-label="团队管理列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">团队</th>
                <th scope="col" className="py-2.5 px-4 font-medium">入队策略 / 状态</th>
                <th scope="col" className="py-2.5 px-4 font-medium">默认路由池</th>
                <th scope="col" className="py-2.5 px-4 font-medium">默认 1d / 7d 额度</th>
                <th scope="col" className="py-2.5 px-4 font-medium">成员 / TL / 待审批</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {teamsError ? (
                <tr>
                  <td colSpan={6} className="py-10 text-center text-[var(--sem-red)]">
                    加载团队列表失败：{teamsErrObj instanceof Error ? teamsErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchTeams()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : teamsLoading ? (
                <tr>
                  <td colSpan={6} className="py-10 text-center text-[var(--text-secondary)]">
                    加载团队列表中…
                  </td>
                </tr>
              ) : pagedTeams.length === 0 ? (
                <tr>
                  <td colSpan={6}>
                    <EmptyState
                      icon={<Users className="w-5 h-5" />}
                      title={teams.length === 0 ? '暂无团队' : '无匹配团队'}
                      description={
                        teams.length === 0
                          ? '在上方创建首个团队并绑定默认路由池，即可邀请成员入队使用。'
                          : '请调整搜索关键词或筛选条件。'
                      }
                    />
                  </td>
                </tr>
              ) : (
                pagedTeams.map((t) => (
                  <tr key={t.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4 font-medium">
                      <div className="flex items-center gap-1.5">
                        <span>{t.name}</span>
                        {t.status === 'disabled' && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                            已停用
                          </span>
                        )}
                      </div>
                    </td>
                    <td className="py-3 px-4 text-[12px]">
                      <span className="px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                        {t.join_policy === 'approval'
                          ? '需审批'
                          : t.join_policy === 'open'
                            ? '开放加入'
                            : t.join_policy === 'join_code'
                              ? '邀请码'
                              : '已关闭'}
                      </span>
                    </td>
                    <td className="py-3 px-4 text-[12px]">
                      {t.default_group_name ? (
                        <span className="px-2 py-0.5 rounded-md bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] font-medium">
                          {t.default_group_name}
                        </span>
                      ) : (
                        <span
                          className="px-2 py-0.5 rounded-md bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-medium"
                          title="默认路由池未配置或已被删除，成员将无法创建 API Key"
                        >
                          未分配（请编辑）
                        </span>
                      )}
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      1d: {formatQuotaUsd(t.default_quota_1d)} · 7d: {formatQuotaUsd(t.default_quota_7d)}
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      {t.member_count ?? 0} 人 · {t.tl_count ?? 0} TL ·{' '}
                      <span className={(t.pending_count ?? 0) > 0 ? 'text-[var(--sem-amber)] font-semibold' : ''}>
                        {t.pending_count ?? 0} 待批
                      </span>
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <div className="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          onClick={() => openTeamQuotaModal(t)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer"
                        >
                          编辑 / 调额
                        </button>
                        <span className="w-px h-4 bg-[var(--border-hairline)] mx-0.5" aria-hidden />
                        <button
                          type="button"
                          aria-label={`删除团队 ${t.name}`}
                          title="删除团队"
                          onClick={() => deleteTeam(t.id, t.name)}
                          className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
                        >
                          <Trash2 className="w-4 h-4" />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
          {teamTotalPages > 1 && (
            <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
              <span className="font-mono-num">
                第 {teamPage} / {teamTotalPages} 页（共 {filteredTeams.length} 个团队）
              </span>
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  disabled={teamPage <= 1}
                  onClick={() => setTeamPage((p) => Math.max(1, p - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={teamPage >= teamTotalPages}
                  onClick={() => setTeamPage((p) => Math.min(teamTotalPages, p + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
        </div>

        <ModalDialog
          open={Boolean(editTeam)}
          onClose={() => setEditTeam(null)}
          title={`编辑团队与额度 — ${editTeam?.name ?? ''}`}
          ariaLabel="调整团队额度"
          maxWidth="max-w-xl"
          busy={tSaving}
          onSubmit={saveTeamQuota}
          footer={
            <>
              <button type="button" disabled={tSaving} onClick={() => setEditTeam(null)} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
                取消
              </button>
              <button type="submit" disabled={tSaving} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
                {tSaving ? '保存中…' : '保存并生效'}
              </button>
            </>
          }
        >
          <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              团队名称
              <input
                required
                maxLength={100}
                value={tName}
                onChange={(e) => setTName(e.target.value)}
                className="g-input text-[13px]"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              团队状态
              <select
                value={tStatus}
                onChange={(e) => setTStatus(e.target.value as 'active' | 'disabled')}
                className="g-input text-[13px]"
              >
                <option value="active">正常启用</option>
                <option value="disabled">已停用</option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认路由池
              <select
                disabled={groupsLoading}
                value={tDefaultGroupId}
                onChange={(e) => {
                  const val = e.target.value;
                  setTDefaultGroupId(val);
                  if (val) {
                    const num = Number(val);
                    setTGroupIds((prev) => (prev.includes(num) ? prev : [...prev, num]));
                  }
                }}
                className="g-input text-[13px]"
              >
                {groupsLoading ? (
                  <option value={tDefaultGroupId}>加载路由池列表中…</option>
                ) : (
                  <>
                    <option value="">未指定</option>
                    {Boolean(tDefaultGroupId) &&
                      !groups.some((g) => String(g.id) === tDefaultGroupId) && (
                        <option value={tDefaultGroupId}>
                          {editTeam?.default_group_name
                            ? `${editTeam.default_group_name}（已停用/已删除）`
                            : `#${tDefaultGroupId}（已停用/加载中）`}
                        </option>
                      )}
                    {groups.map((g) => (
                      <option key={g.id} value={g.id}>
                        {g.name}
                      </option>
                    ))}
                  </>
                )}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              入队策略
              <select value={tJoinPolicy} onChange={(e) => setTJoinPolicy(e.target.value)} className="g-input text-[13px]">
                <option value="approval">需管理员审批</option>
                <option value="open">开放加入</option>
                <option value="join_code">邀请码加入</option>
                <option value="closed">关闭自助加入</option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 1d 日限额 (USD)
              <input
                type="number"
                step="any"
                min="0"
                max="10000000"
                value={tQ1}
                onChange={(e) => setTQ1(e.target.value)}
                placeholder="留空不限，0=封禁"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 7d 周限额 (USD)
              <input
                type="number"
                step="any"
                min="0"
                max="10000000"
                value={tQ7}
                onChange={(e) => setTQ7(e.target.value)}
                placeholder="留空不限，0=封禁"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 5h 窗口限额 (USD)
              <input
                type="number"
                step="any"
                min="0"
                max="10000000"
                value={tQ5h}
                onChange={(e) => setTQ5h(e.target.value)}
                placeholder="留空不限"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认累计总额度 (USD)
              <input
                type="number"
                step="any"
                min="0"
                max="10000000"
                value={tQTotal}
                onChange={(e) => setTQTotal(e.target.value)}
                placeholder="留空不限"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认并发上限（1–500）
              <input
                type="number"
                min="1"
                max="500"
                value={tConc}
                onChange={(e) => setTConc(e.target.value)}
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 RPM 限流（留空不限）
              <input
                type="number"
                min="1"
                max="100000"
                value={tRpm}
                onChange={(e) => setTRpm(e.target.value)}
                placeholder="不限"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            {tJoinPolicy === 'join_code' && (
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
                {editTeam?.has_join_code ? '重置邀请码（留空保持原邀请码）' : '团队邀请码（必填）'}
                <input
                  required={!editTeam?.has_join_code}
                  value={tJoinCode}
                  onChange={(e) => setTJoinCode(e.target.value)}
                  placeholder={editTeam?.has_join_code ? '留空保持当前邀请码' : '请输入新邀请码'}
                  className="g-input text-[13px] font-mono-num"
                />
              </label>
            )}
          </div>

          {/* Multi-pool permission selector */}
          <div className="flex flex-col gap-1.5 pt-2 border-t border-[var(--border-hairline)]">
            <div className="text-[12px] font-medium text-[var(--text-secondary)]">
              允许团队访问的路由池（可多选，移除已绑定池会同步停用对应越界 API Key）
            </div>
            {groupsLoading ? (
              <div className="text-[12px] text-[var(--text-tertiary)]">加载路由池中…</div>
            ) : groups.length === 0 ? (
              <div className="text-[12px] text-[var(--text-tertiary)]">暂无路由池</div>
            ) : (
              <div className="flex flex-wrap gap-2">
                {groups.map((g) => {
                  const selected = tGroupIds.includes(g.id);
                  return (
                    <button
                      key={g.id}
                      type="button"
                      aria-pressed={selected}
                      onClick={() => toggleTeamPool(g.id)}
                      className={`px-3 py-1 rounded-full text-[12px] border transition-colors cursor-pointer ${
                        selected
                          ? 'bg-[var(--brand-pill-bg)] border-[var(--brand-primary)] text-[var(--brand-pill-text)] font-medium'
                          : 'border-[var(--border-hairline)] text-[var(--text-secondary)] hover:bg-[var(--bg-surface-hover)]'
                      }`}
                    >
                      {g.name}
                    </button>
                  );
                })}
              </div>
            )}
          </div>

          <div className="flex items-center justify-between gap-3 pt-2 border-t border-[var(--border-hairline)]">
            <div>
              <div className="text-[13px] font-medium">同步应用到该团队现有成员</div>
              <div className="text-[11px] text-[var(--text-secondary)]">
                {tSyncMembers
                  ? `警告：保存后将覆盖本团队现有非超管成员的额度、并发与 RPM 上限（团队共 ${editTeam?.member_count ?? 0} 名成员，超管不会被覆盖）。`
                  : '默认关闭（仅影响后续新入队成员，保留现有成员自定义额度）。'}
              </div>
            </div>
            <Switch checked={tSyncMembers} onChange={setTSyncMembers} ariaLabel="同步应用到现有成员" />
          </div>
        </ModalDialog>

        {confirmDialogEl}
      </div>
  );
}

function AdminUsersView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());
  const { setConfirmState, confirmDialogEl } = useConfirmAction(toast);

  // Search / filter / pagination for Users
  const [userSearch, setUserSearch] = useState('');
  const [userStatusFilter, setUserStatusFilter] = useState<string>('all');
  const [userPage, setUserPage] = useState(1);

  // Inline user quota edit & row-level busy locks
  const [editUserId, setEditUserId] = useState<number | null>(null);
  const [q1, setQ1] = useState('');
  const [q7, setQ7] = useState('');
  const [conc, setConc] = useState('5');
  const [busyUserIds, setBusyUserIds] = useState<number[]>([]);
  const busyUserIdsRef = useRef<Set<number>>(new Set());

  const lockUserRow = (uid: number): boolean => {
    if (busyUserIdsRef.current.has(uid)) return false;
    busyUserIdsRef.current.add(uid);
    setBusyUserIds(Array.from(busyUserIdsRef.current));
    return true;
  };
  const unlockUserRow = (uid: number) => {
    busyUserIdsRef.current.delete(uid);
    setBusyUserIds(Array.from(busyUserIdsRef.current));
  };

  const invalidateGovernance = () => invalidateGovernanceQueries(qc);

  const { data: teams = [] } = useQuery<TeamItem[]>({
    queryKey: ['admin-teams'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams', { signal })).teams ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const {
    data: users = [],
    isLoading: usersLoading,
    isError: usersError,
    error: usersErrObj,
    refetch: refetchUsers,
  } = useQuery<AdminUserItem[]>({
    queryKey: ['admin-users'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ users: AdminUserItem[] }>('/api/v1/admin/users', { signal })).users ?? [],
    enabled: hasToken,
    staleTime: 30_000,
  });

  // Filtered & paginated users
  const filteredUsers = useMemo(() => {
    const q = userSearch.trim().toLowerCase();
    return users.filter((u) => {
      if (userStatusFilter === 'pending' && u.join_status !== 'pending' && u.status !== 'pending_team') return false;
      if (userStatusFilter === 'disabled' && u.status !== 'disabled') return false;
      if (userStatusFilter === 'active' && u.status !== 'active') return false;
      if (userStatusFilter === 'admin' && u.role !== 'admin') return false;
      if (userStatusFilter === 'tl' && u.team_role !== 'tl') return false;
      if (!q) return true;
      return [u.username, u.email, u.team_name ?? ''].join(' ').toLowerCase().includes(q);
    });
  }, [users, userSearch, userStatusFilter]);

  const userTotalPages = Math.max(1, Math.ceil(filteredUsers.length / USERS_PAGE_SIZE));
  useEffect(() => {
    if (userPage > userTotalPages) setUserPage(userTotalPages);
  }, [userPage, userTotalPages]);
  const pagedUsers = useMemo(
    () => filteredUsers.slice((userPage - 1) * USERS_PAGE_SIZE, userPage * USERS_PAGE_SIZE),
    [filteredUsers, userPage],
  );

  const approveMember = async (teamId: number, userId: number) => {
    if (!lockUserRow(userId)) return;
    try {
      await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/approve`, { method: 'POST' });
      invalidateGovernance();
      toast.success('已批准成员入队');
    } catch (ex) {
      toast.error(ex, '审批入队失败');
    } finally {
      unlockUserRow(userId);
    }
  };

  const toggleTl = async (teamId: number, userId: number, currentRole: string) => {
    if (!lockUserRow(userId)) return;
    try {
      const nextRole = currentRole === 'tl' ? 'member' : 'tl';
      await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/role`, {
        method: 'PUT',
        body: JSON.stringify({ team_role: nextRole }),
      });
      invalidateGovernance();
      toast.success(nextRole === 'tl' ? '已指派为 TL（只读超管视角）' : '已撤销 TL 角色');
    } catch (ex) {
      toast.error(ex, '更新团队角色失败');
    } finally {
      unlockUserRow(userId);
    }
  };

  const saveQuota = async (userId: number) => {
    const q1Check = parseOptionalQuota(q1, '1d 日限额');
    if (!q1Check.ok) {
      toast.error(new Error(q1Check.error));
      return;
    }
    const q7Check = parseOptionalQuota(q7, '7d 周限额');
    if (!q7Check.ok) {
      toast.error(new Error(q7Check.error));
      return;
    }
    const concCheck = parseConcurrency(conc, '并发上限');
    if (!concCheck.ok) {
      toast.error(new Error(concCheck.error));
      return;
    }
    if (!lockUserRow(userId)) return;
    try {
      await apiFetch(`/api/v1/admin/users/${userId}/quota`, {
        method: 'PUT',
        body: JSON.stringify({
          quota_limit_1d: q1Check.value,
          quota_limit_7d: q7Check.value,
          concurrency_limit: concCheck.value,
        }),
      });
      setEditUserId(null);
      invalidateGovernance();
      toast.success('用户限额与并发上限已更新');
    } catch (ex) {
      toast.error(ex, '保存用户限额失败');
    } finally {
      unlockUserRow(userId);
    }
  };

  const toggleUserStatus = (u: AdminUserItem) => {
    const nextDisabled = u.status !== 'disabled';
    const hasActiveTeam = Boolean(u.team_id && u.join_status === 'active');
    const enableStatus = u.role === 'admin' || hasActiveTeam ? 'active' : 'pending_team';
    setConfirmState({
      title: nextDisabled ? '停用用户账号' : '启用用户账号',
      description: nextDisabled
        ? `确认停用用户「${u.email}」？停用后将立即吊销其登录态与数据面调用权限（保留历史记录与成员归属）。`
        : enableStatus === 'pending_team'
          ? `确认重新启用用户「${u.email}」？该成员当前无活跃团队，启用后将恢复为「待入队」状态，需入队审批后方可创建 API Key。`
          : `确认重新启用用户「${u.email}」？启用后该用户可重新登录并发起请求。`,
      confirmLabel: nextDisabled ? '确认停用' : '确认启用',
      danger: nextDisabled,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${u.id}/quota`, {
          method: 'PUT',
          body: JSON.stringify({ status: nextDisabled ? 'disabled' : enableStatus }),
        });
        invalidateGovernance();
        toast.success(nextDisabled ? `已停用用户「${u.email}」` : `已重新启用用户「${u.email}」`);
      },
    });
  };

  const toggleSystemAdmin = (userId: number, email: string, currentRole: string) => {
    const promote = currentRole !== 'admin';
    setConfirmState({
      title: promote ? '授予超级管理员权限' : '撤销超级管理员权限',
      description: promote
        ? `确认将「${email}」设为超级管理员？授予后该用户将拥有全局团队、用户额度、OpenAI 账号池、代理与系统设置的完整读写权限。`
        : `确认取消「${email}」的超级管理员权限？撤销后该用户将立即降级为普通成员（实时生效）。`,
      confirmLabel: promote ? '确认设为超管' : '确认撤销超管',
      danger: !promote,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}/role`, {
          method: 'PUT',
          body: JSON.stringify({ role: promote ? 'admin' : 'member' }),
        });
        invalidateGovernance();
        toast.success(promote ? `已将「${email}」设为超级管理员` : `已取消「${email}」的超级管理员权限`);
      },
    });
  };

  const resetUserQuota = (userId: number, email: string) => {
    setConfirmState({
      title: '原子清零周期用量',
      description: `确认清零用户 ${email} 的 1d / 7d 当前周期用量？该操作通过 ABA 围栏实时生效，不影响历史账单与总限额。`,
      confirmLabel: '确认清零',
      danger: false,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}/reset-quota`, { method: 'POST' });
        invalidateGovernance();
        toast.success(`已清零 ${email} 的 1d / 7d 周期用量`);
      },
    });
  };

  const deleteUser = (userId: number, email: string) => {
    setConfirmState({
      title: '删除用户账号',
      description: `确认删除用户「${email}」？删除后将立即移出所属团队、吊销其名下全部 API Key 并阻止登录（历史调用记录与审计日志将保留）。`,
      confirmLabel: '确认删除',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}`, { method: 'DELETE' });
        invalidateGovernance();
        toast.success(`已删除用户「${email}」`);
      },
    });
  };

  const requestReassignTeam = (u: AdminUserItem, nextTeamIdStr: string) => {
    const nextTid = nextTeamIdStr ? Number(nextTeamIdStr) : null;
    if (nextTid === (u.team_id ?? null)) return;
    const nextTeamName = nextTid
      ? teams.find((t) => t.id === nextTid)?.name ?? `#${nextTid}`
      : '未分配团队（移出当前团队）';
    setConfirmState({
      title: '确认变更用户所属团队',
      description: `确认将用户「${u.email}」调配至「${nextTeamName}」？变更后该用户仅属于旧团队专属路由池的活跃 API Key 将被自动停用。`,
      confirmLabel: '确认变更',
      danger: nextTid === null,
      onConfirm: async () => {
        if (!lockUserRow(u.id)) return;
        try {
          await apiFetch(`/api/v1/admin/users/${u.id}/team`, {
            method: 'PUT',
            body: JSON.stringify({ team_id: nextTid }),
          });
          invalidateGovernance();
          toast.success(`已将「${u.email}」变更至「${nextTeamName}」`);
        } finally {
          unlockUserRow(u.id);
        }
      },
    });
  };

  return (
    <div className="flex flex-col gap-6">
      <div>
        <h1 className="text-[24px] font-semibold tracking-tight">用户、团队角色与额度管控</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          配置自然日 1d（00:00–23:59）/ 自然周 7d（周一 00:00–周日 23:59）限额（留空 = 不限，0 = 封禁）、并发上限、审批入队、停用/启用及一键设/撤 TL
        </p>
      </div>

      {/* Users search & filter */}
      <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
        <div className="relative flex-1 min-w-[220px]">
          <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
          <input
            value={userSearch}
            onChange={(e) => { setUserSearch(e.target.value); setUserPage(1); }}
            placeholder="搜索用户名、邮箱或所属团队…"
            className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
          />
          {userSearch && (
            <button
              type="button"
              aria-label="清空用户搜索"
              onClick={() => { setUserSearch(''); setUserPage(1); }}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          )}
        </div>
        <select
          aria-label="按用户状态或角色筛选"
          value={userStatusFilter}
          onChange={(e) => { setUserStatusFilter(e.target.value); setUserPage(1); }}
          className="g-input py-1.5 px-3 text-[13px]"
        >
          <option value="all">全部用户</option>
          <option value="active">正常活跃</option>
          <option value="pending">待审批入队</option>
          <option value="disabled">已停用</option>
          <option value="tl">TL</option>
          <option value="admin">超级管理员</option>
        </select>
        <span className="text-[12px] font-mono-num text-[var(--text-tertiary)] ml-auto">
          {filteredUsers.length} / {users.length} 名用户
        </span>
      </div>

      <div className="g-card overflow-x-auto">
        <table aria-label="用户与额度管理列表" className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
              <th scope="col" className="py-2.5 px-4 font-medium">用户</th>
              <th scope="col" className="py-2.5 px-4 font-medium">团队与角色</th>
              <th scope="col" className="py-2.5 px-4 font-medium min-w-[230px]">1d / 7d 消耗与限额</th>
              <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {usersError ? (
              <tr>
                <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                  加载用户列表失败：{usersErrObj instanceof Error ? usersErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchUsers()} className="underline ml-2 cursor-pointer">
                    重试
                  </button>
                </td>
              </tr>
            ) : usersLoading ? (
              <tr>
                <td colSpan={4} className="py-10 text-center text-[var(--text-secondary)]">
                  加载用户列表中…
                </td>
              </tr>
            ) : pagedUsers.length === 0 ? (
              <tr>
                <td colSpan={4}>
                  <EmptyState
                    icon={<Users className="w-5 h-5" />}
                    title={users.length === 0 ? '暂无用户' : '未找到匹配的用户'}
                    description={
                      users.length === 0
                        ? '尚未有成员注册，请在系统设置中配置企业邮箱白名单。'
                        : '请调整搜索关键词或状态筛选条件。'
                    }
                  />
                </td>
              </tr>
            ) : (
              pagedUsers.map((u) => {
                const uid = u.id;
                const tid = u.team_id ?? null;
                const isEditing = editUserId === uid;
                const rowBusy = busyUserIds.includes(uid);
                return (
                  <tr key={uid} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4">
                      <div className="font-medium flex flex-wrap items-center gap-1.5">
                        <span>{u.username || '—'}</span>
                        {u.role === 'admin' && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]">
                            Admin
                          </span>
                        )}
                        {u.status === 'disabled' && (
                          <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">
                            已停用
                          </span>
                        )}
                      </div>
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                        {u.email || '—'}
                      </div>
                    </td>
                    <td className="py-3 px-4">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <select
                          aria-label={`变更用户 ${u.email} 所属团队`}
                          disabled={rowBusy}
                          value={tid ? String(tid) : ''}
                          onChange={(e) => requestReassignTeam(u, e.target.value)}
                          className="g-input py-1 px-2 text-[12px] disabled:opacity-50"
                        >
                          <option value="">未分配团队</option>
                          {tid != null && !teams.some((t) => t.id === tid) && (
                            <option value={String(tid)}>
                              {u.team_name
                                ? `${u.team_name}（已停用/加载中）`
                                : `#${tid}（已停用/加载中）`}
                            </option>
                          )}
                          {teams.map((t) => (
                            <option key={t.id} value={t.id}>
                              {t.name}
                            </option>
                          ))}
                        </select>
                        {tid && u.join_status === 'pending' && (
                          <button
                            type="button"
                            disabled={rowBusy}
                            onClick={() => void approveMember(tid, uid)}
                            className="g-btn-primary px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50"
                          >
                            <Check className="w-3 h-3" /> 批准入队
                          </button>
                        )}
                        {tid && u.join_status === 'active' && (
                          <button
                            key={u.team_role === 'tl' ? 'tl' : 'member'}
                            type="button"
                            disabled={rowBusy}
                            title={u.team_role === 'tl' ? '点击撤销 TL 角色' : '点击设为 TL'}
                            onClick={() => void toggleTl(tid, uid, u.team_role ?? 'member')}
                            className={`px-2.5 py-1 rounded-full text-[11px] font-medium inline-flex items-center gap-1 cursor-pointer disabled:opacity-50 ${
                              u.team_role === 'tl'
                                ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                                : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                            }`}
                          >
                            <Shield className="w-3 h-3" />
                            {u.team_role === 'tl' ? 'TL' : '设为 TL'}
                          </button>
                        )}
                      </div>
                    </td>
                    <td className="py-3 px-4">
                      {isEditing ? (
                        <div className="grid grid-cols-1 sm:grid-cols-3 gap-1.5">
                          <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                            1d (USD)
                            <input
                              type="number"
                              step="any"
                              min="0"
                              max="10000000"
                              value={q1}
                              onChange={(e) => setQ1(e.target.value)}
                              placeholder="不限"
                              className="g-input py-1 px-2 text-[12px] font-mono-num"
                            />
                          </label>
                          <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                            7d (USD)
                            <input
                              type="number"
                              step="any"
                              min="0"
                              max="10000000"
                              value={q7}
                              onChange={(e) => setQ7(e.target.value)}
                              placeholder="不限"
                              className="g-input py-1 px-2 text-[12px] font-mono-num"
                            />
                          </label>
                          <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                            并发上限
                            <input
                              type="number"
                              min="1"
                              max="500"
                              value={conc}
                              onChange={(e) => setConc(e.target.value)}
                              placeholder="5"
                              className="g-input py-1 px-2 text-[12px] font-mono-num"
                            />
                          </label>
                        </div>
                      ) : (
                        <div className="flex flex-col gap-1">
                          <QuotaBar compact label="1d" used={toNum(u.usage_1d)} limit={parseLimit(u.quota_limit_1d)} />
                          <QuotaBar compact label="7d" used={toNum(u.usage_7d)} limit={parseLimit(u.quota_limit_7d)} />
                        </div>
                      )}
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      {isEditing ? (
                        <div className="inline-flex gap-1.5">
                          <button
                            type="button"
                            disabled={rowBusy}
                            onClick={() => void saveQuota(uid)}
                            className="g-btn-primary px-3 py-1 text-[12px] cursor-pointer disabled:opacity-50"
                          >
                            {rowBusy ? '保存中…' : '保存'}
                          </button>
                          <button
                            type="button"
                            disabled={rowBusy}
                            onClick={() => setEditUserId(null)}
                            className="g-btn-outline px-3 py-1 text-[12px] cursor-pointer"
                          >
                            取消
                          </button>
                        </div>
                      ) : (
                        <div className="inline-flex items-center gap-1.5">
                          <button
                            key={u.role}
                            type="button"
                            disabled={rowBusy}
                            onClick={() => toggleSystemAdmin(uid, u.email, u.role)}
                            className={`px-2.5 py-1 rounded-full text-[12px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50 ${
                              u.role === 'admin' ? 'g-btn-tonal' : 'g-btn-outline'
                            }`}
                            title={u.role === 'admin' ? '撤销超级管理员权限' : '授予超级管理员权限'}
                          >
                            <Shield className="w-3 h-3" />
                            {u.role === 'admin' ? '取消超管' : '设为超管'}
                          </button>
                          <button
                            type="button"
                            disabled={rowBusy}
                            onClick={() => {
                              setEditUserId(uid);
                              setQ1(u.quota_limit_1d != null && u.quota_limit_1d !== '' ? String(Number(u.quota_limit_1d)) : '');
                              setQ7(u.quota_limit_7d != null && u.quota_limit_7d !== '' ? String(Number(u.quota_limit_7d)) : '');
                              setConc(String(u.concurrency_limit ?? 5));
                            }}
                            className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer disabled:opacity-50"
                          >
                            调额
                          </button>
                          <button
                            type="button"
                            disabled={rowBusy}
                            onClick={() => resetUserQuota(uid, u.email)}
                            className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50"
                            title="一键原子清零 1d / 7d 周期用量"
                          >
                            <RotateCcw className="w-3 h-3" /> 清零
                          </button>
                          <button
                            key={u.status}
                            type="button"
                            disabled={rowBusy}
                            onClick={() => toggleUserStatus(u)}
                            className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50"
                            title={u.status === 'disabled' ? '重新启用用户账号' : '停用用户账号'}
                          >
                            {u.status === 'disabled' ? (
                              <>
                                <UserCheck className="w-3 h-3 text-[var(--sem-green)]" /> 启用
                              </>
                            ) : (
                              <>
                                <Ban className="w-3 h-3 text-[var(--sem-amber)]" /> 停用
                              </>
                            )}
                          </button>
                          <span className="w-px h-4 bg-[var(--border-hairline)] mx-0.5" aria-hidden />
                          <button
                            type="button"
                            disabled={rowBusy}
                            aria-label={`删除用户 ${u.email}`}
                            onClick={() => deleteUser(uid, u.email)}
                            className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer disabled:opacity-50"
                            title="删除用户账号"
                          >
                            <Trash2 className="w-4 h-4" />
                          </button>
                        </div>
                      )}
                    </td>
                  </tr>
                );
              })
            )}
          </tbody>
        </table>
        {userTotalPages > 1 && (
          <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
            <span className="font-mono-num">
              第 {userPage} / {userTotalPages} 页（共 {filteredUsers.length} 名用户）
            </span>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                disabled={userPage <= 1}
                onClick={() => setUserPage((p) => Math.max(1, p - 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                <ChevronLeft className="w-3.5 h-3.5" /> 上一页
              </button>
              <button
                type="button"
                disabled={userPage >= userTotalPages}
                onClick={() => setUserPage((p) => Math.min(userTotalPages, p + 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                下一页 <ChevronRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        )}
      </div>
      {confirmDialogEl}
    </div>
  );
}
