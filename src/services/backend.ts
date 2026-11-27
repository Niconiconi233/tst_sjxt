/**
 * Rust 后端（Tauri command）调用封装。
 *
 * 运行在 Tauri 桌面壳中时使用 SQLite 持久化；
 * 运行在普通浏览器（如本地预览）时自动降级到 localStorage，
 * 由 services/repository.ts 负责选择具体实现。
 */
import type { UserDataset } from '@/mock/seed';
import type {
  AuditDocument,
  AuditGroup,
  AuditProject,
  TodoItem,
} from '@/types';
import type { SystemUser } from '@/types/user';
import type { DictItem } from '@/types/dict';
import type { AuditorRecord } from '@/types/auditor';

/** 是否运行在 Tauri 桌面容器内 */
export function isTauriRuntime(): boolean {
  if (typeof window === 'undefined') return false;
  return '__TAURI_INTERNALS__' in window || '__TAURI__' in window;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauriRuntime()) {
    throw new Error('未连接 Rust 后端：当前为浏览器预览环境');
  }
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(cmd, args);
}

export interface AppInfo {
  name: string;
  version: string;
  tauriVersion: string;
  platform: string;
  dbPath: string;
}

/** 从数据库读出的模板附件（base64 内容 + 原始文件名） */
export interface DictFilePayload {
  fileName: string;
  dataBase64: string;
}

/** 组长端邀请码（Rust share::InviteInfo） */
export interface InviteInfo {
  id: string;
  ownerId: string;
  projectId: string;
  groupId: string;
  code: string;
  /** 是否已有人使用（多人码看 usedCount） */
  used: boolean;
  usedBy?: string;
  usedAt?: string;
  revoked: boolean;
  createdAt: string;
  expiresAt: string;
  /** 名额上限：0 = 不限人数 */
  maxUses: number;
  /** 已加入人数 */
  usedCount: number;
}

/** 组长端「通过邀请码加入的成员」列表项 */
export interface InviteMemberRow {
  code: string;
  auditorId: string;
  joinedAt: string;
  name: string;
  department: string;
  title: string;
  phone: string;
}

/** join / sync 的响应（Rust handle_join） */
export interface JoinResponse {
  ok: boolean;
  auditorId: string;
  created: boolean;
  memberAdded: boolean;
  project: Record<string, unknown> | null;
  group: Record<string, unknown> | null;
  leaderName: string;
  orgName: string;
  serverTime: string;
  /** 本人身份令牌（多人邀请码靠它区分成员） */
  memberToken?: string;
  usedCount?: number;
  maxUses?: number;
  /** 组长端数据版本号：变化即代表成员端该刷新 */
  rev?: number;
}

export const backend = {
  available: isTauriRuntime(),

  ping: () => call<string>('ping'),
  appInfo: () => call<AppInfo>('app_info'),
  dbFilePath: () => call<string>('db_file_path'),
  revealDbFile: () => call<void>('reveal_db_file'),

  /* 业务字典（下拉选项，全库共享） */
  listDict: () => call<DictItem[]>('list_dict'),
  saveDictItem: (item: DictItem) => call<DictItem>('save_dict_item', { item }),
  deleteDictItem: (id: string) => call<void>('delete_dict_item', { id }),
  restoreDictDefaults: () => call<DictItem[]>('restore_dict_defaults'),

  /* 文书模板附件（挂在 doc_template 条目上） */
  uploadDictFile: (id: string, fileName: string, dataBase64: string, updatedAt: string) =>
    call<DictItem>('upload_dict_file', { id, fileName, dataBase64, updatedAt }),
  readDictFile: (id: string) => call<DictFilePayload>('read_dict_file', { id }),
  deleteDictFile: (id: string) => call<DictItem>('delete_dict_file', { id }),

  /* 应用级键值配置 */
  loadAppSettings: () => call<Record<string, string>>('load_app_settings'),
  saveAppSetting: (key: string, value: string) => call<void>('save_app_setting', { key, value }),

  /* 审计人员名册（全库共享） */
  listAuditors: () => call<AuditorRecord[]>('list_auditors'),
  saveAuditor: (item: AuditorRecord) => call<AuditorRecord>('save_auditor', { item }),
  deleteAuditor: (id: string) => call<void>('delete_auditor', { id }),
  restoreDefaultAuditors: () => call<AuditorRecord[]>('restore_default_auditors'),

  /* 局域网审计组同步（邀请码 / 同步服务 / 成员端客户端） */
  createGroupInvite: (ownerId: string, projectId: string, groupId: string, maxUses = 0) =>
    call<InviteInfo>('create_group_invite', { ownerId, projectId, groupId, maxUses }),
  listGroupInvites: (ownerId: string, projectId: string) =>
    call<InviteInfo[]>('list_group_invites', { ownerId, projectId }),
  listInviteMembers: (ownerId: string, projectId: string) =>
    call<InviteMemberRow[]>('list_invite_members', { ownerId, projectId }),
  revokeGroupInvite: (ownerId: string, inviteId: string) =>
    call<void>('revoke_group_invite', { ownerId, inviteId }),
  startShareServer: (ownerId: string, port: number) =>
    call<number>('start_share_server', { ownerId, port }),
  stopShareServer: () => call<void>('stop_share_server'),
  shareServerStatus: () =>
    call<{ running: boolean; port: number; ownerId: string }>('share_server_status'),
  localAddresses: () => call<string[]>('local_addresses'),
  probeRemoteLeader: (host: string) => call<Record<string, unknown>>('probe_remote_leader', { host }),
  joinRemoteGroup: (host: string, code: string, profile: Record<string, unknown>) =>
    call<JoinResponse>('join_remote_group', { host, code, profile }),
  /** token：加入时拿到的 memberToken，用于定位「我」；老数据可省略 */
  syncRemoteGroup: (host: string, code: string, token?: string) =>
    call<JoinResponse>('sync_remote_group', { host, code, token }),
  pushRemoteProgress: (host: string, code: string, updates: Record<string, unknown>[], token?: string) =>
    call<{ ok: boolean; syncedAt: string; rev?: number }>('push_remote_progress', {
      host,
      code,
      token,
      updates,
    }),
  /** 订阅组长端变化：SSE 长连接，失败自动降级为轮询（事件名 share:remote-change） */
  startRemoteWatch: (host: string, code: string, token?: string) =>
    call<void>('start_remote_watch', { host, code, token }),
  stopRemoteWatch: () => call<void>('stop_remote_watch'),

  /* 账户 */
  listUsers: () => call<SystemUser[]>('list_users'),
  listDeletedUsers: () => call<SystemUser[]>('list_deleted_users'),
  saveUser: (user: SystemUser) => call<SystemUser>('save_user', { user }),
  touchLogin: (id: string, time: string) => call<void>('touch_login', { id, time }),
  /** 注销账户：逻辑删除，仅打标记 */
  deleteUser: (id: string, time: string) => call<void>('delete_user', { id, time }),
  /** 注销账户：物理删除，账户与名下数据一并从库中清除 */
  purgeUser: (id: string) => call<void>('purge_user', { id }),
  restoreUser: (id: string) => call<void>('restore_user', { id }),

  /* 工作台数据 */
  loadWorkspace: (ownerId: string) => call<UserDataset>('load_workspace', { ownerId }),
  seedWorkspace: (ownerId: string, ds: UserDataset) =>
    call<boolean>('seed_workspace', {
      ownerId,
      projects: ds.projects,
      groups: ds.groups,
      documents: ds.documents,
      todos: ds.todos,
    }),
  resetWorkspace: (ownerId: string) => call<void>('reset_workspace', { ownerId }),

  /* 审计项目 */
  createProject: (ownerId: string, item: AuditProject) =>
    call<void>('create_project', { ownerId, item }),
  updateProject: (ownerId: string, item: AuditProject) =>
    call<void>('update_project', { ownerId, item }),
  deleteProject: (ownerId: string, id: string) => call<void>('delete_project', { ownerId, id }),

  /* 审计组 */
  createGroup: (ownerId: string, item: AuditGroup) => call<void>('create_group', { ownerId, item }),
  updateGroup: (ownerId: string, item: AuditGroup) => call<void>('update_group', { ownerId, item }),
  deleteGroup: (ownerId: string, id: string) => call<void>('delete_group', { ownerId, id }),

  /* 审计工作文件 */
  createDocument: (ownerId: string, item: AuditDocument) =>
    call<void>('create_document', { ownerId, item }),
  updateDocument: (ownerId: string, item: AuditDocument) =>
    call<void>('update_document', { ownerId, item }),
  deleteDocument: (ownerId: string, id: string) => call<void>('delete_document', { ownerId, id }),
  getDocumentContent: (id: string) => call<string>('get_document_content', { id }),
  saveDocumentContent: (ownerId: string, id: string, content: string, updatedAt: string) =>
    call<void>('save_document_content', { ownerId, id, content, updatedAt }),

  /* 待办 */
  createTodo: (ownerId: string, item: TodoItem) => call<void>('create_todo', { ownerId, item }),
  deleteTodo: (ownerId: string, id: string) => call<void>('delete_todo', { ownerId, id }),
};
