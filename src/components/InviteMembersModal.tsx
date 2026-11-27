/**
 * 邀请成员加入审计组（组长端）。
 *
 * 使用场景两处：
 * 1. GroupCreate 第三步「成员与分工」——组还是草稿，成员加入后先进入页面
 *    的成员列表，随组一起保存；
 * 2. GroupDetail——组已成立，服务端收到加入请求后会直接把成员写进组，
 *    前端只需同步内存状态。
 *
 * 邀请码是**多人共用**的：一个码可以拉齐整个审计组（默认不限人数，也可设名额），
 * 组里 4 个人用同一个码同时加入都能成功。弹窗里展示的人名清单来自数据库
 * （invite_members），不是本窗口的临时记录，关掉再打开也在。
 */
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  Alert,
  App,
  Button,
  InputNumber,
  Modal,
  Popconfirm,
  Space,
  Table,
  Tag,
  Typography,
} from 'antd';
import { CopyOutlined, ReloadOutlined, StopOutlined } from '@ant-design/icons';
import dayjs from 'dayjs';
import { backend, isTauriRuntime, type InviteInfo, type InviteMemberRow } from '@/services/backend';
import { useAuth } from '@/store/authStore';
import type { AuditGroup, AuditProject, GroupMember } from '@/types';
import type { AuditorRecord } from '@/types/auditor';

const DEFAULT_PORT = 7830;

interface Props {
  open: boolean;
  onClose: () => void;
  project: AuditProject;
  /** 已成立的组（GroupDetail 场景）；草稿态传 undefined */
  group?: AuditGroup;
  /** 草稿态：新成员加入时回调，由页面把成员放进成员列表 */
  onMemberJoined?: (member: GroupMember) => void;
  /** 草稿态：页面成员列表里已有的 id，用于把「已加入但还没进表」的人补齐 */
  existingMemberIds?: string[];
  /** 已成立组：成员被服务端写入后回调（页面刷新内存里的组） */
  onGroupChanged?: () => void;
}

export default function InviteMembersModal({
  open,
  onClose,
  project,
  group,
  onMemberJoined,
  existingMemberIds,
  onGroupChanged,
}: Props) {
  const { message } = App.useApp();
  const { currentUser } = useAuth();
  const [invite, setInvite] = useState<InviteInfo | null>(null);
  const [invites, setInvites] = useState<InviteInfo[]>([]);
  const [joined, setJoined] = useState<InviteMemberRow[]>([]);
  const [addresses, setAddresses] = useState<string[]>([]);
  const [port, setPort] = useState<number>(DEFAULT_PORT);
  const [maxUses, setMaxUses] = useState<number>(0);
  const [serverOn, setServerOn] = useState(false);
  const [booting, setBooting] = useState(false);
  const [error, setError] = useState('');
  const unlistenRef = useRef<(() => void) | null>(null);

  const projectRef = useRef(project);
  projectRef.current = project;
  const groupRef = useRef(group);
  groupRef.current = group;

  /** 页面成员表格里已有的 id（草稿态对齐用） */
  const existingRef = useRef<Set<string>>(new Set());
  existingRef.current = new Set(existingMemberIds ?? []);

  /**
   * 草稿态：把「已通过邀请码加入、但还没进成员表格」的人补齐。
   *
   * 不依赖 share:member-joined 实时事件——那个事件只在成员加入的瞬间发一次，
   * 弹窗晚开、页面刚刷新、监听器尚未就绪时都会错过，成员就永远进不了表格。
   * 这里改为每次拉到已加入名册时做一次差集对齐，事件只负责实时提示。
   */
  const syncDraftMembers = useCallback(
    async (list: InviteMemberRow[]) => {
      if (!onMemberJoined) return;
      const pending = list.filter((r) => !existingRef.current.has(r.auditorId));
      if (!pending.length) return;
      let all: AuditorRecord[] = [];
      try {
        all = await backend.listAuditors();
      } catch {
        return;
      }
      for (const row of pending) {
        const record = all.find((r) => r.id === row.auditorId);
        if (!record) continue;
        existingRef.current.add(row.auditorId);
        onMemberJoined({
          memberId: record.id,
          auditor: {
            ...record,
            gender: record.gender === '女' ? '女' : '男',
            capableRoles: record.capableRoles as GroupMember['auditor']['capableRoles'],
          },
          role: '审计员',
          duty: '',
          responsibleItems: [],
          joinDate: dayjs().format('YYYY-MM-DD'),
          onSite: true,
        });
      }
    },
    [onMemberJoined],
  );

  const refreshMembers = useCallback(async () => {
    if (!currentUser) return;
    try {
      const list = await backend.listInviteMembers(currentUser.id, project.id);
      setJoined(list);
      void syncDraftMembers(list);
    } catch {
      /* 列表仅展示用，取不到不影响邀请 */
    }
  }, [currentUser, project.id, syncDraftMembers]);

  const refreshInvites = useCallback(async () => {
    if (!currentUser) return;
    try {
      setInvites(await backend.listGroupInvites(currentUser.id, project.id));
    } catch {
      /* 忽略：历史列表仅展示用 */
    }
  }, [currentUser, project.id]);

  /** 生成新码（旧码未使用则先作废，避免列表里堆一堆有效码） */
  const createInvite = useCallback(
    async (quota: number) => {
      if (!currentUser) return;
      try {
        const info = await backend.createGroupInvite(
          currentUser.id,
          project.id,
          group?.id ?? '',
          quota,
        );
        setInvite(info);
        void refreshInvites();
      } catch (err) {
        setError(String(err));
      }
    },
    [currentUser, project.id, group?.id, refreshInvites],
  );

  const isActive = (x: InviteInfo) =>
    !x.revoked &&
    dayjs(x.expiresAt).isAfter(dayjs()) &&
    (x.maxUses === 0 || x.usedCount < x.maxUses);

  /* 打开弹窗：启动服务 → 复用/生成邀请码 → 拉已加入名册 → 订阅加入事件 */
  useEffect(() => {
    if (!open || !isTauriRuntime() || !currentUser) return;
    let alive = true;
    setBooting(true);
    setError('');

    (async () => {
      try {
        const status = await backend.shareServerStatus();
        if (!status.running || status.ownerId !== currentUser.id) {
          const realPort = await backend.startShareServer(currentUser.id, port);
          if (alive) setPort(realPort);
        }
        const st = await backend.shareServerStatus();
        if (!alive) return;
        setServerOn(st.running);
        if (st.running && st.port) setPort(st.port);
        setAddresses(await backend.localAddresses());

        // 已有可用码就复用，不再每次打开都新建一个
        const list = await backend.listGroupInvites(currentUser.id, project.id);
        if (!alive) return;
        setInvites(list);
        const usable = list.find((x) => isActive(x) && (x.groupId || '') === (group?.id ?? ''));
        if (usable) {
          setInvite(usable);
          setMaxUses(usable.maxUses);
        } else {
          await createInvite(0);
        }
        await refreshMembers();
      } catch (err) {
        if (alive) setError(String(err));
      } finally {
        if (alive) setBooting(false);
      }
    })();

    // 成员加入 → 实时提示 + 拉取已加入名册（内部做草稿对齐）
    (async () => {
      try {
        const { listen } = await import('@tauri-apps/api/event');
        const un = await listen<Record<string, unknown>>('share:member-joined', (evt) => {
          const p = evt.payload;
          if (p.projectId !== projectRef.current.id) return;
          if (p.groupId) onGroupChanged?.();
          void refreshMembers();
          message.success(
            `${String(p.name ?? '新成员')} 已通过邀请码加入${p.groupId ? '审计组' : ''}`,
          );
        });
        unlistenRef.current = un as unknown as () => void;
      } catch {
        /* 非桌面环境 */
      }
    })();

    return () => {
      alive = false;
      unlistenRef.current?.();
      unlistenRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, currentUser?.id, project.id, group?.id]);

  const hostText = addresses.length ? `${addresses[0]}:${port}` : `:${port}`;

  const copy = async (text: string, tip: string) => {
    try {
      await navigator.clipboard.writeText(text);
      message.success(tip);
    } catch {
      message.warning('复制失败，请手动选择复制');
    }
  };

  const regenerate = async () => {
    if (!currentUser) return;
    try {
      if (invite && !invite.revoked && invite.usedCount === 0) {
        await backend.revokeGroupInvite(currentUser.id, invite.id);
      }
      await createInvite(maxUses);
      message.success('已生成新邀请码');
    } catch (err) {
      message.error(String(err));
    }
  };

  const stopServer = async () => {
    try {
      await backend.stopShareServer();
      setServerOn(false);
      message.info('同步服务已停止，成员将无法加入或同步进度');
    } catch (err) {
      message.error(String(err));
    }
  };

  const startServer = async () => {
    if (!currentUser) return;
    try {
      const real = await backend.startShareServer(currentUser.id, port);
      setPort(real);
      setServerOn(true);
      setAddresses(await backend.localAddresses());
      message.success(`同步服务已启动，端口 ${real}`);
    } catch (err) {
      message.error(String(err));
    }
  };

  const groupMemberIds = new Set((group?.members ?? []).map((m) => m.memberId));
  const quotaText = invite ? (invite.maxUses === 0 ? '不限人数' : `限 ${invite.maxUses} 人`) : '—';

  return (
    <Modal
      title="邀请成员加入审计组"
      open={open}
      onCancel={onClose}
      width={720}
      footer={
        <Space>
          {!serverOn && (
            <Button icon={<ReloadOutlined />} onClick={startServer}>
              启动同步服务
            </Button>
          )}
          {serverOn && (
            <Button icon={<StopOutlined />} onClick={stopServer}>
              停止同步服务
            </Button>
          )}
          <Button type="primary" onClick={onClose}>
            完成
          </Button>
        </Space>
      }
    >
      <Space direction="vertical" size={12} style={{ width: '100%' }}>
        <Alert
          type="info"
          showIcon
          message="把下面的「地址 + 邀请码」发到组里，全组共用一个码：成员在「工作台 → 加入审计项目」里输入即可，几个人同时加入都可以。加入后个人资料自动进入你的审计人员名册。"
        />

        {error && <Alert type="error" showIcon message={error} />}

        <Space align="center" wrap>
          <Typography.Text type="secondary">本机地址：</Typography.Text>
          <Typography.Text copyable={{ text: hostText }} style={{ fontSize: 16 }}>
            <b>{hostText}</b>
          </Typography.Text>
          <span style={{ color: serverOn ? '#52c41a' : '#faad14' }}>
            {serverOn ? '● 同步服务运行中' : '○ 同步服务已停止'}
          </span>
          <InputNumber
            size="small"
            min={1024}
            max={65535}
            value={port}
            onChange={(v) => v && setPort(v)}
            disabled={serverOn}
            style={{ width: 100 }}
          />
        </Space>

        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: 12,
            padding: '12px 16px',
            background: '#f5f7fa',
            borderRadius: 8,
          }}
        >
          <div>
            <div style={{ fontSize: 12, color: '#5a6675' }}>
              邀请码（48 小时有效 · {quotaText}）
            </div>
            <div style={{ fontSize: 26, letterSpacing: 4, fontWeight: 600, fontFamily: 'monospace' }}>
              {invite?.code ?? (booting ? '生成中…' : '—')}
            </div>
            <div style={{ fontSize: 12, color: '#8a94a3' }}>
              {invite
                ? `已加入 ${invite.usedCount} 人 · 过期时间 ${invite.expiresAt}`
                : '正在准备邀请码'}
            </div>
          </div>
          <div style={{ flex: 1 }} />
          <Space direction="vertical" size={4}>
            <Button
              size="small"
              icon={<CopyOutlined />}
              onClick={() => copy(`${hostText} ${invite?.code ?? ''}`, '已复制地址与邀请码')}
            >
              复制完整信息
            </Button>
            <Popconfirm
              title="重新生成邀请码"
              description="旧码若还没人使用会一并作废，已加入的成员不受影响。"
              okText="生成"
              cancelText="取消"
              onConfirm={regenerate}
            >
              <Button size="small" icon={<ReloadOutlined />} disabled={!invite}>
                重新生成
              </Button>
            </Popconfirm>
          </Space>
        </div>

        <Space align="center" size={8}>
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            名额上限
          </Typography.Text>
          <InputNumber
            size="small"
            min={0}
            max={200}
            value={maxUses}
            onChange={(v) => setMaxUses(v ?? 0)}
            style={{ width: 90 }}
            addonAfter="人"
          />
          <Typography.Text type="secondary" style={{ fontSize: 11 }}>
            0 = 不限人数（推荐，全组共用一个码）；改了之后点「重新生成」生效
          </Typography.Text>
        </Space>

        <div>
          <div style={{ fontWeight: 600, marginBottom: 8 }}>
            已通过邀请码加入的成员（{joined.length} 人）
          </div>
          {joined.length === 0 ? (
            <Typography.Text type="secondary">
              还没有人加入。提示：草稿组邀请的成员会先进入「成员与分工」列表，保存审计组后才正式成立。
            </Typography.Text>
          ) : (
            <Table<InviteMemberRow>
              size="small"
              pagination={false}
              dataSource={joined}
              rowKey="auditorId"
              columns={[
                { title: '姓名', dataIndex: 'name', width: 90 },
                { title: '部门', dataIndex: 'department', width: 150 },
                { title: '职务', dataIndex: 'title', width: 110 },
                { title: '电话', dataIndex: 'phone', width: 130 },
                { title: '加入时间', dataIndex: 'joinedAt', width: 160 },
                {
                  title: '',
                  dataIndex: 'auditorId',
                  width: 90,
                  render: (v: string) =>
                    groupMemberIds.has(v) ? <Tag color="green">已入组</Tag> : <Tag color="blue">待组保存</Tag>,
                },
              ]}
            />
          )}
        </div>

        {invites.length > 0 && (
          <div>
            <div style={{ fontWeight: 600, marginBottom: 8, fontSize: 13 }}>
              该项目的邀请码记录
            </div>
            <Table<InviteInfo>
              size="small"
              pagination={false}
              dataSource={invites}
              rowKey="id"
              columns={[
                { title: '邀请码', dataIndex: 'code', width: 110 },
                {
                  title: '名额',
                  dataIndex: 'maxUses',
                  width: 90,
                  render: (v: number) => (v === 0 ? '不限' : `${v} 人`),
                },
                { title: '已加入', dataIndex: 'usedCount', width: 80 },
                {
                  title: '状态',
                  dataIndex: 'revoked',
                  width: 160,
                  render: (_: unknown, r: InviteInfo) =>
                    r.revoked ? (
                      <Tag>已作废</Tag>
                    ) : isActive(r) ? (
                      <Tag color="blue">有效</Tag>
                    ) : (
                      <Tag color="default">已过期/已满</Tag>
                    ),
                },
                { title: '过期时间', dataIndex: 'expiresAt', width: 170 },
                {
                  title: '',
                  width: 80,
                  render: (_: unknown, r: InviteInfo) =>
                    isActive(r) ? (
                      <Button
                        size="small"
                        type="link"
                        danger
                        onClick={async () => {
                          if (!currentUser) return;
                          await backend.revokeGroupInvite(currentUser.id, r.id);
                          void refreshInvites();
                          if (invite?.id === r.id) setInvite(null);
                        }}
                      >
                        作废
                      </Button>
                    ) : null,
                },
              ]}
            />
          </div>
        )}
      </Space>
    </Modal>
  );
}
