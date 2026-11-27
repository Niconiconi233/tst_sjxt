/**
 * 成员端：把组长端返回的快照落成本机「只读共享副本」。
 *
 * 加入（join）与刷新（sync）共用这一份逻辑，避免两处各写一套导致
 * 「项目同步了、审计组没同步」这类不一致。
 *
 * 三条约定：
 * 1. 组里的「我」要映射到本机名册 id（组长的名册 id 与成员本机不是同一套），
 *    并保留本机尚未推送的进度，不能被远端快照覆盖掉；
 * 2. 项目/组都打上 shared 元数据（组长地址、邀请码、memberToken），
 *    界面据此进入只读模式并启用「刷新/填报」；
 * 3. 远端没返回组时不动本机的组，别把已有的组删掉。
 */
import dayjs from 'dayjs';
import type { AuditGroup, AuditProject, GroupMember, SharedMeta } from '@/types';
import type { JoinResponse } from '@/services/backend';

export interface ApplySnapshotArgs {
  resp: JoinResponse;
  /** 基础元数据（host / code / memberToken / leaderName / selfAuditorId …） */
  meta: SharedMeta;
  /** 本机名册里「我」的姓名，用于按姓名兜底认人 */
  myName?: string;
  projects: AuditProject[];
  groups: AuditGroup[];
  addProject: (p: AuditProject) => void;
  updateProject: (id: string, patch: Partial<AuditProject>) => void;
  addGroup: (g: AuditGroup) => void;
  updateGroup: (id: string, patch: Partial<AuditGroup>) => void;
}

export interface ApplySnapshotResult {
  projectId: string | null;
  /** 本机落库的组 id（组长还没成立组时为 null） */
  groupId: string | null;
  /** 本次是否把「我」补进了组 */
  memberAdded: boolean;
}

export function applyRemoteSnapshot(args: ApplySnapshotArgs): ApplySnapshotResult {
  const { resp, meta: baseMeta } = args;
  const meta: SharedMeta = { ...baseMeta, lastSyncAt: dayjs().format('YYYY-MM-DD HH:mm') };
  const project = (resp.project as unknown as AuditProject | null) ?? null;
  const group = (resp.group as unknown as AuditGroup | null) ?? null;

  let projectId: string | null = project?.id ?? null;
  const localProject = projectId ? args.projects.find((p) => p.id === projectId) : undefined;

  // ---- 1. 项目 ----
  // 顺序：先落项目、再落组。addGroup 会给项目 groupCount +1，
  // 若反过来写，新项目会被 addProject 的 groupCount:0 覆盖掉。
  if (project) {
    if (localProject) {
      // 计数列（组数/文件数/问题数）以本机为准：远端快照里的 groupCount 是组长电脑上的，
      // 直接合并会与 addGroup 的 +1 叠加成双倍。
      const { groupCount: _g, docCount: _d, issueCount: _i, ...rest } = project;
      args.updateProject(localProject.id, { ...rest, shared: meta });
    } else {
      args.addProject({
        ...project,
        shared: meta,
        groupCount: 0,
        docCount: 0,
        issueCount: 0,
        progress: project.progress ?? 0,
        tags: project.tags ?? [],
      });
    }
  }

  // ---- 2. 组 ----
  let groupId: string | null = null;
  if (group) {
    const localGroup = args.groups.find((g) => g.id === group.id);
    const myId = meta.selfAuditorId;
    const localMine = myId ? localGroup?.members.find((m) => m.memberId === myId) : undefined;
    const isMe = (m: GroupMember) =>
      !!myId &&
      ((resp.auditorId && m.memberId === resp.auditorId) ||
        (!args.myName ? false : m.auditor?.name === args.myName));

    const members: GroupMember[] = (group.members ?? []).map((m) =>
      isMe(m)
        ? {
            ...m,
            memberId: myId as string,
            auditor: { ...m.auditor, id: myId as string },
            // 本机未推送的进度优先，避免刷新把人刚填的东西抹掉
            progress: localMine?.progress ?? m.progress,
          }
        : m,
    );
    const value: AuditGroup = { ...group, members, memberCount: members.length, shared: meta };
    groupId = group.id;
    if (localGroup) args.updateGroup(localGroup.id, value);
    else args.addGroup(value);
  }

  return { projectId, groupId, memberAdded: Boolean(resp.memberAdded) };
}
