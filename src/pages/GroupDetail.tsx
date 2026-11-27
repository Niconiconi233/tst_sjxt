import { useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate, useParams } from 'react-router-dom';
import {
  Alert,
  App,
  Avatar,
  Button,
  Card,
  Col,
  Descriptions,
  Empty,
  Input,
  InputNumber,
  Modal,
  Popconfirm,
  Row,
  Select,
  Slider,
  Space,
  Table,
  Tabs,
  Tag,
  Timeline,
  Typography,
} from 'antd';
import type { TableProps } from 'antd';
import {
  ArrowLeftOutlined,
  CheckCircleOutlined,
  DeleteOutlined,
  EditOutlined,
  EnvironmentOutlined,
  FileAddOutlined,
  SafetyCertificateOutlined,
  SyncOutlined,
  TeamOutlined,
  UserAddOutlined,
} from '@ant-design/icons';
import { AuditorCell, RoleTag } from '@/components/BizTag';
import AuditorPicker from '@/components/AuditorPicker';
import InviteMembersModal from '@/components/InviteMembersModal';
import dayjs from 'dayjs';
import { useUserData } from '@/store/userData';
import { useDict } from '@/store/dictStore';
import { usePermission } from '@/utils/permissions';
import { useAuditors } from '@/store/auditorStore';
import { useAuth } from '@/store/authStore';
import { backend, isTauriRuntime } from '@/services/backend';
import { applyRemoteSnapshot } from '@/utils/sharedSync';
import { bizColors } from '@/theme';
import type { AuditGroup, AuditProject, Auditor, GroupMember, GroupRole, MemberProgress } from '@/types';

const STATUS_COLOR: Record<string, string> = {
  组建中: '#8a94a6',
  已成立: '#1a5fb4',
  现场实施: '#b7791f',
  已撤离: '#1a7f4b',
};

const LOGS = [
  { time: '2026-03-18 17:10', who: '陈志远', what: '组织学习审计"八不准"工作纪律' },
  { time: '2026-03-12 09:30', who: '冯丽娟', what: '提交本周工作日志与考勤登记' },
  { time: '2026-03-02 08:40', who: '陈志远', what: '审计组进点，召开进点见面会' },
  { time: '2026-02-20 14:20', who: '系统', what: '审计组组建完成，共 7 名成员' },
];

export default function GroupDetail() {
  const { id } = useParams();
  const navigate = useNavigate();
  const { message } = App.useApp();
  const { groups, projects, documents, updateGroup, updateProject, addGroup, addProject, removeGroup, reload } =
    useUserData();
  const { labels } = useDict();
  const { auditors } = useAuditors();
  const { currentUser } = useAuth();
  const { can } = usePermission();
  const roles = labels('role');
  const [members, setMembers] = useState<GroupMember[] | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [editing, setEditing] = useState(false);
  const [inviteOpen, setInviteOpen] = useState(false);
  const [progressOpen, setProgressOpen] = useState(false);
  const [progressDraft, setProgressDraft] = useState<MemberProgress[]>([]);
  const [syncing, setSyncing] = useState(false);

  const group = useMemo(() => groups.find((g) => g.id === id), [id, groups]);
  const data = members ?? group?.members ?? [];
  const groupDocs = useMemo(() => documents.filter((d) => d.groupId === id), [id, documents]);
  const groupProject = useMemo(
    () => projects.find((p) => p.id === group?.projectId),
    [projects, group?.projectId],
  );
  /** 成员端：这是从组长同步来的共享组 */
  const isShared = Boolean(group?.shared);
  const shared = group?.shared;

  /* 局域网同步：服务端直接写库，收到事件后整包刷新内存 */
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let un1: (() => void) | null = null;
    let un2: (() => void) | null = null;
    void (async () => {
      try {
        const { listen } = await import('@tauri-apps/api/event');
        un1 = (await listen('share:member-joined', () => void reload())) as unknown as () => void;
        un2 = (await listen('share:progress-updated', () => void reload())) as unknown as () => void;
      } catch {
        /* 非桌面环境 */
      }
    })();
    return () => {
      un1?.();
      un2?.();
    };
  }, [reload]);

  /**
   * 邀请弹窗只用到项目的 id 与名称。组引用的项目若不在当前账户的项目列表里
   * （跨账户的历史数据、或项目已被删除），也必须能打开弹窗——否则按钮点了毫无反应，
   * 而成员端会一直 Connection refused（服务根本没启动）。
   */
  const inviteProject = useMemo<AuditProject>(
    () =>
      groupProject ??
      ({
        id: group?.projectId ?? '',
        name: group?.projectName ?? '审计项目',
      } as AuditProject),
    [groupProject, group?.projectId, group?.projectName],
  );

  /** 我的成员记录（共享组按加入时映射的本机名册 id 定位） */
  const myMember = useMemo(() => {
    if (!isShared || !group) return undefined;
    return (
      group.members.find((m) => m.memberId === shared?.selfAuditorId) ??
      group.members.find((m) => m.auditor.name === currentUser?.name)
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isShared, group, shared?.selfAuditorId, currentUser?.name]);

  /* ---------------- 成员端：订阅组长端变化（SSE 主推 + 轮询保底） ---------------- */

  // 用 ref 拿「最新的刷新函数」，避免把整个 effect 绑在回调身份上反复重订阅
  const refreshRef = useRef<((silent?: boolean) => Promise<void>) | null>(null);

  useEffect(() => {
    if (!isShared || !shared || !isTauriRuntime()) return;
    let alive = true;
    let un: (() => void) | null = null;
    let pending: ReturnType<typeof setTimeout> | null = null;
    void backend.startRemoteWatch(shared.host, shared.code, shared.memberToken).catch(() => {});

    void (async () => {
      try {
        const { listen } = await import('@tauri-apps/api/event');
        const off = await listen('share:remote-change', () => {
          // 合并抖动：800ms 内的多条事件只触发一次静默刷新
          if (pending) clearTimeout(pending);
          pending = setTimeout(() => {
            pending = null;
            if (alive) void refreshRef.current?.(true);
          }, 800);
        });
        if (alive) un = off as unknown as () => void;
        else off();
      } catch {
        /* 非桌面环境 */
      }
    })();

    return () => {
      alive = false;
      if (pending) clearTimeout(pending);
      un?.();
      void backend.stopRemoteWatch().catch(() => {});
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isShared, shared?.host, shared?.code, shared?.memberToken]);

  if (!group) {
    return (
      <Card>
        <Empty description="未找到该审计组">
          <Button onClick={() => navigate('/groups')}>返回审计组台账</Button>
        </Empty>
      </Card>
    );
  }

  const lockedIds = [
    group.members.find((m) => m.role === '审计组长')?.memberId,
    group.members.find((m) => m.role === '主审')?.memberId,
  ].filter(Boolean) as string[];

  const update = (mid: string, patch: Partial<GroupMember>) =>
    setMembers((prev) => (prev ?? group.members).map((m) => (m.memberId === mid ? { ...m, ...patch } : m)));

  const remove = (mid: string) =>
    setMembers((prev) => (prev ?? group.members).filter((m) => m.memberId !== mid));

  /* ---------------- 成员表 ---------------- */
  const memberColumns: TableProps<GroupMember>['columns'] = [
    {
      title: '成员',
      key: 'auditor',
      width: 210,
      render: (_, r) => <AuditorCell auditor={r.auditor} />,
    },
    {
      title: '组内角色',
      dataIndex: 'role',
      width: 120,
      render: (v: GroupRole, r) =>
        editing ? (
          <Select
            size="small"
            value={v}
            style={{ width: '100%' }}
            options={roles.map((x) => ({ value: x, label: x }))}
            onChange={(val) => update(r.memberId, { role: val })}
          />
        ) : (
          <RoleTag role={v} />
        ),
    },
    {
      title: '负责审计事项',
      dataIndex: 'responsibleItems',
      render: (v: string[], r) =>
        editing ? (
          <Select
            size="small"
            mode="multiple"
            value={v}
            style={{ width: '100%' }}
            placeholder="请选择"
            onChange={(val) => update(r.memberId, { responsibleItems: val })}
            options={[...new Set(data.flatMap((m) => m.responsibleItems))].map((i) => ({ value: i, label: i }))}
          />
        ) : (
          <Space size={4} wrap>
            {v.map((i) => (
              <Tag key={i} style={{ fontSize: 11, marginInlineEnd: 0 }}>
                {i}
              </Tag>
            ))}
          </Space>
        ),
    },
    {
      title: '分工说明',
      dataIndex: 'duty',
      ellipsis: true,
      render: (v: string, r) =>
        editing ? (
          <Input size="small" value={v} onChange={(e) => update(r.memberId, { duty: e.target.value })} />
        ) : (
          <span style={{ fontSize: 12 }}>{v || '—'}</span>
        ),
    },
    { title: '入组日期', dataIndex: 'joinDate', width: 110 },
    {
      title: '驻场',
      dataIndex: 'onSite',
      width: 70,
      render: (v: boolean) =>
        v ? (
          <Tag color="blue" style={{ fontSize: 11, marginInlineEnd: 0 }}>
            驻场
          </Tag>
        ) : (
          <span className="text-muted">—</span>
        ),
    },
    {
      title: '事项进度',
      key: 'progress',
      width: 230,
      render: (_, r) => {
        const ps = r.progress ?? [];
        if (!ps.length) return <span className="text-muted">未填报</span>;
        return (
          <Space size={4} wrap>
            {ps.map((p) => (
              <Tag
                key={p.item}
                color={p.percent >= 100 ? 'green' : 'blue'}
                style={{ fontSize: 11, marginInlineEnd: 0 }}
                title={`${p.note || '无备注'} · ${p.updatedAt}`}
              >
                {p.item} {p.percent}%
              </Tag>
            ))}
          </Space>
        );
      },
    },
    ...(editing
      ? [
          {
            title: '',
            key: 'op',
            width: 40,
            render: (_: unknown, r: GroupMember) => (
              <Button
                type="text"
                danger
                size="small"
                icon={<DeleteOutlined />}
                disabled={lockedIds.includes(r.memberId)}
                onClick={() => remove(r.memberId)}
              />
            ),
          },
        ]
      : []),
  ];

  /* ---------------- 分工矩阵 ---------------- */
  const matrixItems = [...new Set(data.flatMap((m) => m.responsibleItems))];
  const matrixColumns: TableProps<{ item: string }>['columns'] = [
    {
      title: '审计事项',
      dataIndex: 'item',
      width: 160,
      fixed: 'left',
      render: (v: string) => <span style={{ fontSize: 12, fontWeight: 500 }}>{v}</span>,
    },
    ...data.map((m) => ({
      title: (
        <div style={{ textAlign: 'center', lineHeight: 1.3 }}>
          <div style={{ fontSize: 12 }}>{m.auditor.name}</div>
          <div style={{ fontSize: 10, color: '#8a94a6', fontWeight: 400 }}>{m.role}</div>
        </div>
      ),
      key: m.memberId,
      align: 'center' as const,
      render: (_: unknown, row: { item: string }) =>
        m.responsibleItems.includes(row.item) ? (
          <CheckCircleOutlined style={{ color: bizColors.success, fontSize: 14 }} />
        ) : (
          <span className="text-muted">·</span>
        ),
    })),
  ];

  const docColumns: TableProps<(typeof groupDocs)[number]>['columns'] = [
    {
      title: '文件标题',
      dataIndex: 'title',
      render: (v: string, r) => (
        <div>
          <Typography.Link style={{ fontSize: 13 }} onClick={() => navigate('/documents')}>
            {v}
          </Typography.Link>
          <div className="text-muted mono" style={{ fontSize: 11 }}>
            {r.code}
          </div>
        </div>
      ),
    },
    { title: '类别', dataIndex: 'category', width: 120 },
    {
      title: '状态',
      dataIndex: 'status',
      width: 90,
      render: (v: string) => (
        <Tag color={bizColors.docStatus[v as keyof typeof bizColors.docStatus]} style={{ fontSize: 11, marginInlineEnd: 0 }}>
          {v}
        </Tag>
      ),
    },
    { title: '起草人', dataIndex: 'authorName', width: 90 },
    { title: '版本', dataIndex: 'version', width: 70 },
    { title: '更新时间', dataIndex: 'updatedAt', width: 130 },
  ];

  /* ---------------- 共享组（成员端）---------------- */

  /**
   * 拉取组长端最新项目 / 组快照，落回本机（保留共享元数据与本机进度）。
   * silent = true 时由实时通道触发：不转圈、不弹提示，失败静默。
   */
  const refreshFromLeader = async (silent = false) => {
    if (!shared) return;
    if (!silent) setSyncing(true);
    try {
      const resp = await backend.syncRemoteGroup(shared.host, shared.code, shared.memberToken);
      const res = applyRemoteSnapshot({
        resp,
        meta: shared,
        myName: currentUser?.name,
        projects,
        groups,
        addProject,
        updateProject,
        addGroup,
        updateGroup,
      });
      if (!silent) {
        message.success(
          res.groupId
            ? '已同步组长端最新的项目与审计组'
            : '已同步项目；组长还没保存审计组，保存后再刷新即可',
        );
      }
    } catch (err) {
      if (!silent) message.error(String(err));
    } finally {
      if (!silent) setSyncing(false);
    }
  };
  refreshRef.current = refreshFromLeader;

  /** 打开进度填报：行 = 负责事项 ∪ 已填报事项 */
  const openProgress = () => {
    const items = [
      ...new Set([...(myMember?.responsibleItems ?? []), ...(myMember?.progress ?? []).map((p) => p.item)]),
    ];
    if (!items.length) {
      message.info('组长还没有给你分配审计事项，可先刷新组长数据');
      return;
    }
    const cur = myMember?.progress ?? [];
    setProgressDraft(items.map((item) => cur.find((p) => p.item === item) ?? { item, percent: 0, note: '', updatedAt: '' }));
    setProgressOpen(true);
  };

  /** 保存进度到本机；push = 同时推送给组长 */
  const saveProgress = async (push: boolean) => {
    if (!myMember || !group) return;
    const stamp = dayjs().format('YYYY-MM-DD HH:mm');
    const nextMembers = (members ?? group.members).map((m) =>
      m.memberId === myMember.memberId
        ? { ...m, progress: progressDraft.map((p) => ({ ...p, updatedAt: stamp })) }
        : m,
    );
    updateGroup(group.id, { members: nextMembers, memberCount: nextMembers.length });
    setMembers(null);
    if (push && shared) {
      try {
        const resp = await backend.pushRemoteProgress(
          shared.host,
          shared.code,
          progressDraft.map((p) => ({ item: p.item, percent: p.percent, note: p.note })),
          shared.memberToken,
        );
        updateGroup(group.id, { shared: { ...shared, lastSyncAt: resp.syncedAt || stamp } });
        message.success('进度已同步到组长端');
      } catch (err) {
        message.warning(`本机已保存，但同步失败：${String(err)}（组长端需开机并保持系统运行）`);
      }
    } else {
      message.success('进度已保存到本机');
    }
    setProgressOpen(false);
  };

  return (
    <div className="page">
      {/* ---------- 头部 ---------- */}
      <div className="detail-hero">
        <Button type="text" size="small" icon={<ArrowLeftOutlined />} onClick={() => navigate('/groups')}>
          返回台账
        </Button>
        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 16, flexWrap: 'wrap' }}>
          <div style={{ flex: 1, minWidth: 320 }}>
            <h3 className="detail-hero__title">
              <TeamOutlined style={{ color: bizColors.primary }} />
              {group.name}
              <Tag color={STATUS_COLOR[group.status]} style={{ fontSize: 11, marginInlineEnd: 0 }}>
                {group.status}
              </Tag>
              <Tag style={{ fontSize: 11, marginInlineEnd: 0 }}>
                {group.memberCount} 人
              </Tag>
              {isShared && (
                <Tag color="purple" style={{ fontSize: 11, marginInlineEnd: 0 }}>
                  组长同步 · 只读
                </Tag>
              )}
            </h3>
            <div className="detail-hero__meta">
              <span>所属项目：{group.projectName}</span>
              <span>
                <EnvironmentOutlined /> {group.location}
              </span>
              <span>
                {group.establishDate} ~ {group.planEndDate}
              </span>
              {isShared && shared && (
                <span>
                  组长：{shared.leaderName} · 最近同步：{shared.lastSyncAt ?? '从未'}
                </span>
              )}
            </div>
          </div>
          <Space>
            {isShared && (
              <>
                <Button
                  icon={<SyncOutlined spin={syncing} />}
                  loading={syncing}
                  onClick={() => void refreshFromLeader()}
                >
                  刷新组长数据
                </Button>
                <Button type="primary" icon={<CheckCircleOutlined />} onClick={openProgress}>
                  填报我的进度
                </Button>
              </>
            )}
            {!isShared && can('group:edit') && (
            <Button
              icon={<EditOutlined />}
              onClick={() => {
                if (editing) {
                  // 保存成员与分工到当前账户的 SQLite 空间
                  updateGroup(group.id, { members: data, memberCount: data.length });
                  setMembers(null);
                  setEditing(false);
                  message.success('组内成员与分工已保存');
                } else {
                  setMembers(group.members);
                  setEditing(true);
                  message.info('已进入编辑模式，可调整角色、分工与驻场状态');
                }
              }}
            >
              {editing ? '保存分工' : '调整分工'}
            </Button>
            )}
            {!isShared && can('group:edit') && (
              <>
                <Button icon={<UserAddOutlined />} onClick={() => setPickerOpen(true)}>
                  增补成员
                </Button>
                {isTauriRuntime() && (
                  <Button
                    icon={<TeamOutlined />}
                    onClick={() => {
                      if (!inviteProject.id) {
                        message.warning('该审计组没有关联到审计项目，无法生成邀请码；请从审计项目页重新组建审计组');
                        return;
                      }
                      setInviteOpen(true);
                    }}
                  >
                    邀请成员加入
                  </Button>
                )}
              </>
            )}
            {!isShared && can('doc:create') && (
              <Button
                icon={<FileAddOutlined />}
                onClick={() => navigate(`/documents/new?project=${group.projectId}&group=${group.id}`)}
              >
                起草文件
              </Button>
            )}
            {!isShared && can('group:delete') && (
              <Popconfirm
                title="撤销该审计组？"
                description="审计组将被删除，已关联的工作文件会解除关联但不会被删除。"
                okText="确认撤销"
                cancelText="取消"
                okButtonProps={{ danger: true }}
                onConfirm={() => {
                  removeGroup(group.id);
                  message.success('审计组已撤销');
                  navigate('/groups');
                }}
              >
                <Button danger icon={<DeleteOutlined />}>
                  撤销审计组
                </Button>
              </Popconfirm>
            )}
            <Button type="primary" onClick={() => navigate(`/projects/${group.projectId}`)}>
              查看所属项目
            </Button>
          </Space>
        </div>
        <div style={{ marginTop: 12, display: 'flex', gap: 8, alignItems: 'center', flexWrap: 'wrap' }}>
          <span className="text-muted" style={{ fontSize: 12 }}>
            成员：
          </span>
          {data.map((m) => (
            <Space key={m.memberId} size={4} style={{ background: '#f7f9fb', padding: '2px 8px', borderRadius: 3 }}>
              <Avatar size={20} style={{ backgroundColor: m.auditor.avatarColor, fontSize: 10 }}>
                {m.auditor.name.slice(-2)}
              </Avatar>
              <span style={{ fontSize: 12 }}>{m.auditor.name}</span>
              <span className="text-muted" style={{ fontSize: 11 }}>
                {m.role}
              </span>
            </Space>
          ))}
        </div>
      </div>

      <Row gutter={12}>
        {[
          { label: '组内成员', value: data.length, unit: '人' },
          { label: '驻场人员', value: data.filter((m) => m.onSite).length, unit: '人' },
          { label: '分配事项', value: matrixItems.length, unit: '项' },
          { label: '组内文件', value: groupDocs.length, unit: '份' },
        ].map((s) => (
          <Col span={6} key={s.label}>
            <div className="stat-card" style={{ padding: '10px 14px' }}>
              <div>
                <div className="stat-card__value" style={{ fontSize: 20, color: bizColors.primary }}>
                  {s.value}
                  <span style={{ fontSize: 12, marginLeft: 2, color: '#8a94a6', fontWeight: 400 }}>{s.unit}</span>
                </div>
                <div className="stat-card__title">{s.label}</div>
              </div>
            </div>
          </Col>
        ))}
      </Row>

      <Card size="small" styles={{ body: { paddingTop: 8 } }}>
        <Tabs
          items={[
            {
              key: 'members',
              label: `成员与分工（${data.length}）`,
              children: (
                <Table
                  rowKey="memberId"
                  size="small"
                  columns={memberColumns}
                  dataSource={data}
                  pagination={false}
                  scroll={{ x: 980 }}
                />
              ),
            },
            {
              key: 'matrix',
              label: '分工矩阵',
              children: matrixItems.length ? (
                <Table
                  rowKey="item"
                  size="small"
                  columns={matrixColumns}
                  dataSource={matrixItems.map((item) => ({ item }))}
                  pagination={false}
                  scroll={{ x: 'max-content' }}
                  bordered
                />
              ) : (
                <Empty description="尚未分配审计事项" />
              ),
            },
            {
              key: 'discipline',
              label: '廉政与纪律',
              children: (
                <Row gutter={16}>
                  <Col span={14}>
                    <Alert
                      type="warning"
                      showIcon
                      icon={<SafetyCertificateOutlined />}
                      message="审计组廉政纪律要求"
                      description={<div style={{ fontSize: 12, lineHeight: 1.8 }}>{group.disciplineNote ?? '严格遵守审计"八不准"工作纪律，不得接受被审计单位宴请、礼品。'}</div>}
                      style={{ marginBottom: 12 }}
                    />
                    <Descriptions bordered size="small" column={2} styles={{ label: { width: 110 } }}>
                      <Descriptions.Item label="廉政监督员">
                        {data.find((m) => m.role === '廉政监督员')?.auditor.name ?? '未设置'}
                      </Descriptions.Item>
                      <Descriptions.Item label="承诺书签订">已签订（{data.length} 人）</Descriptions.Item>
                      <Descriptions.Item label="纪律告知">已送达被审计单位</Descriptions.Item>
                      <Descriptions.Item label="举报渠道">已公示</Descriptions.Item>
                    </Descriptions>
                  </Col>
                  <Col span={10}>
                    <Typography.Title level={5} style={{ fontSize: 13, marginTop: 0 }}>
                      廉政工作记录
                    </Typography.Title>
                    <Timeline
                      items={[
                        { color: 'green', children: '审计组集中签订廉政承诺书（2026-02-20）' },
                        { color: 'green', children: '向被审计单位送达"八不准"告知书（2026-03-02）' },
                        { color: 'blue', children: '开展廉政教育集中学习（2026-03-18）' },
                        { color: 'gray', children: '现场结束前廉政纪律执行情况报告（待提交）' },
                      ]}
                    />
                  </Col>
                </Row>
              ),
            },
            {
              key: 'docs',
              label: `组内文件（${groupDocs.length}）`,
              children: (
                <div>
                  {!isShared && can('doc:create') && (
                    <div style={{ marginBottom: 10 }}>
                      <Button
                        size="small"
                        icon={<FileAddOutlined />}
                        onClick={() => navigate(`/documents/new?project=${group.projectId}&group=${group.id}`)}
                      >
                        起草文件
                      </Button>
                    </div>
                  )}
                  <Table
                    rowKey="id"
                    size="small"
                    columns={docColumns}
                    dataSource={groupDocs}
                    pagination={false}
                    locale={{ emptyText: '该审计组暂无工作文件' }}
                  />
                </div>
              ),
            },
            {
              key: 'logs',
              label: '组内日志',
              children: (
                <Timeline
                  items={LOGS.map((l) => ({
                    children: (
                      <div>
                        <div style={{ fontSize: 13 }}>{l.what}</div>
                        <div className="text-muted" style={{ fontSize: 11 }}>
                          {l.who} · {l.time}
                        </div>
                      </div>
                    ),
                  }))}
                />
              ),
            },
          ]}
        />
      </Card>

      <AuditorPicker
        open={pickerOpen}
        selectedIds={data.map((m) => m.memberId)}
        onCancel={() => setPickerOpen(false)}
        onOk={(ids) => {
          const cur = members ?? group.members;
          const added = ids
            .filter((i) => !cur.some((m) => m.memberId === i))
            .map((mid) => ({ mid, auditor: auditors.find((a) => a.id === mid) }))
            .filter((x): x is { mid: string; auditor: Auditor } => !!x.auditor);
          setMembers([
            ...cur,
            ...added.map(({ mid, auditor }) => ({
              memberId: mid,
              auditor,
              role: '审计员' as GroupRole,
              duty: '',
              responsibleItems: [],
              joinDate: group.establishDate,
              onSite: true,
            })),
          ]);
          setPickerOpen(false);
          if (added.length) message.success(`已增补 ${added.length} 名成员，记得「保存分工」`);
        }}
      />

      {!isShared && group && (
        <InviteMembersModal
          open={inviteOpen}
          onClose={() => setInviteOpen(false)}
          project={inviteProject}
          group={group}
          onGroupChanged={() => void reload()}
        />
      )}

      <Modal
        title="填报我的审计事项进度"
        open={progressOpen}
        onCancel={() => setProgressOpen(false)}
        width={560}
        footer={
          <Space>
            <Button onClick={() => void saveProgress(false)}>保存到本机</Button>
            <Button type="primary" onClick={() => void saveProgress(true)}>
              同步到组长
            </Button>
          </Space>
        }
      >
        <Alert
          type="info"
          showIcon
          style={{ marginBottom: 12 }}
          message="「同步到组长」会把进度推送到组长电脑；组长端未开机时可以先「保存到本机」，之后再同步。"
        />
        {progressDraft.map((row, idx) => (
          <div key={row.item} style={{ marginBottom: 16 }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
              <span style={{ fontWeight: 500, fontSize: 13 }}>{row.item}</span>
              <InputNumber
                size="small"
                min={0}
                max={100}
                value={row.percent}
                onChange={(v) =>
                  setProgressDraft((prev) =>
                    prev.map((p, i) => (i === idx ? { ...p, percent: v ?? 0 } : p)),
                  )
                }
                style={{ width: 80 }}
                addonAfter="%"
              />
            </div>
            <Slider
              value={row.percent}
              onChange={(v) =>
                setProgressDraft((prev) => prev.map((p, i) => (i === idx ? { ...p, percent: v } : p)))
              }
            />
            <Input
              size="small"
              placeholder="进度说明（可选）"
              value={row.note}
              onChange={(e) =>
                setProgressDraft((prev) =>
                  prev.map((p, i) => (i === idx ? { ...p, note: e.target.value } : p)),
                )
              }
            />
          </div>
        ))}
      </Modal>
    </div>
  );
}
