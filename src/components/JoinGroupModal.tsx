/**
 * 成员端：凭「组长地址 + 邀请码」加入审计项目。
 *
 * 流程：先「测试连接」确认能找到组长（显示组长名 / 机关名），再「加入」。
 * 加入成功后：
 * - 个人资料经组长端验证（一次性邀请码）自动写入组长的人员名册；
 * - 组长端返回项目与审计组快照，在本机落一份**只读共享**副本
 *   （shared 元数据记录组长地址、邀请码与本机名册 id），之后可在
 *   审计组详情里填报进度并同步给组长。
 */
import { useMemo, useState } from 'react';
import {
  Alert,
  App,
  Button,
  Descriptions,
  Form,
  Input,
  Modal,
  Select,
  Space,
  Typography,
} from 'antd';
import { ApiOutlined, TeamOutlined } from '@ant-design/icons';
import dayjs from 'dayjs';
import { backend, isTauriRuntime, type JoinResponse } from '@/services/backend';
import { applyRemoteSnapshot } from '@/utils/sharedSync';
import { useAuth } from '@/store/authStore';
import { useAuditors } from '@/store/auditorStore';
import { useDict } from '@/store/dictStore';
import { useUserData } from '@/store/userData';
import type { AuditGroup, AuditProject, SharedMeta } from '@/types';

interface Props {
  open: boolean;
  onClose: () => void;
}

type Profile = {
  name: string;
  gender: '男' | '女';
  department: string;
  title: string;
  qualification: string;
  code: string;
  phone: string;
  email: string;
  capableRoles: string[];
};

export default function JoinGroupModal({ open, onClose }: Props) {
  const { message } = App.useApp();
  const { currentUser } = useAuth();
  const { labels } = useDict();
  const { auditors, save: saveAuditor } = useAuditors();
  const { projects, groups, addProject, updateProject, addGroup, updateGroup } = useUserData();
  const [form] = Form.useForm<Profile>();
  const [host, setHost] = useState('');
  const [code, setCode] = useState('');
  const [probing, setProbing] = useState(false);
  const [joining, setJoining] = useState(false);
  const [probed, setProbed] = useState<{ leaderName: string; orgName: string } | null>(null);
  const [result, setResult] = useState<JoinResponse | null>(null);

  const roleOptions = useMemo(() => labels('role').map((r) => ({ label: r, value: r })), [labels]);

  const initial: Partial<Profile> = useMemo(
    () => ({
      name: currentUser?.name ?? '',
      gender: '男',
      department: currentUser?.department ?? '',
      title: currentUser?.title ?? '',
      qualification: '',
      code: currentUser?.employeeCode ?? '',
      phone: '',
      email: '',
      capableRoles: currentUser?.role ? [currentUser.role] : [],
    }),
    [currentUser],
  );

  if (!isTauriRuntime()) {
    return (
      <Modal open={open} onCancel={onClose} footer={null} title="加入审计项目">
        <Alert type="warning" showIcon message="加入审计组需要桌面版（Tauri）环境，浏览器预览不可用。" />
      </Modal>
    );
  }

  const probe = async () => {
    if (!host.trim() || !code.trim()) {
      message.warning('请填写组长地址与邀请码');
      return;
    }
    setProbing(true);
    try {
      const resp = await backend.probeRemoteLeader(host);
      setProbed({
        leaderName: String(resp.leaderName ?? ''),
        orgName: String(resp.orgName ?? ''),
      });
      message.success('已连接组长端');
    } catch (err) {
      setProbed(null);
      message.error(String(err));
    } finally {
      setProbing(false);
    }
  };

  const join = async () => {
    let profile: Profile;
    try {
      profile = await form.validateFields();
    } catch {
      return;
    }
    if (!host.trim() || !code.trim()) {
      message.warning('请填写组长地址与邀请码');
      return;
    }
    setJoining(true);
    try {
      const resp = await backend.joinRemoteGroup(host, code.trim().toUpperCase(), profile);
      persistSnapshot(resp, profile);
      setResult(resp);
      message.success('加入成功！个人资料已同步到组长端');
    } catch (err) {
      message.error(String(err));
    } finally {
      setJoining(false);
    }
  };

  /** 把组长端快照落成本机只读共享数据 */
  const persistSnapshot = (resp: JoinResponse, profile: Profile) => {
    const joinedAt = dayjs().format('YYYY-MM-DD HH:mm');
    // 1. 本机名册里确保有「我」，拿到本机 auditor id
    const exist = auditors.find(
      (a) => (profile.code && a.code === profile.code) || (profile.phone && a.phone === profile.phone) || a.name === profile.name,
    );
    const selfId =
      exist?.id ??
      `au_${Date.now()}`; // saveAuditor 内部会落库
    if (!exist) {
      void saveAuditor({
        id: selfId,
        name: profile.name,
        code: profile.code,
        gender: profile.gender,
        department: profile.department,
        title: profile.title,
        qualification: profile.qualification,
        phone: profile.phone,
        email: profile.email,
        capableRoles: profile.capableRoles,
        busyProjects: 0,
        avatarColor: '#2563eb',
        sortOrder: 999,
        enabled: true,
        builtin: false,
      });
    }

    const meta: SharedMeta = {
      host: host.trim(),
      code: code.trim().toUpperCase(),
      // 邀请码是多人共用的，token 才是「我是谁」；不存它，之后刷新/填报就认不出人
      memberToken: resp.memberToken,
      leaderName: resp.leaderName,
      orgName: resp.orgName,
      joinedAt,
      selfAuditorId: selfId,
    };

    applyRemoteSnapshot({
      resp,
      meta,
      myName: profile.name,
      projects,
      groups,
      addProject,
      updateProject,
      addGroup,
      updateGroup,
    });
  };

  return (
    <Modal
      title="加入审计项目"
      open={open}
      onCancel={onClose}
      width={640}
      footer={
        result ? (
          <Button type="primary" onClick={onClose}>
            完成
          </Button>
        ) : (
          <Space>
            <Button icon={<ApiOutlined />} loading={probing} onClick={probe}>
              测试连接
            </Button>
            <Button type="primary" icon={<TeamOutlined />} loading={joining} onClick={join}>
              加入
            </Button>
          </Space>
        )
      }
    >
      {result ? (
        <Space direction="vertical" size={12} style={{ width: '100%' }}>
          <Alert
            type="success"
            showIcon
            message={`已加入「${(result.project as unknown as AuditProject | null)?.name ?? '审计项目'}」`}
            description={
              result.group
                ? `审计组：${(result.group as unknown as AuditGroup).name}。到「审计组台账」打开该组，可查看分工并填报自己的事项进度。`
                : '组长还没保存审计组。等组长保存后，到「审计项目」打开本项目、点右上角「同步组长数据」，审计组和分工就会同步过来。'
            }
          />
          <Descriptions size="small" column={1} bordered>
            <Descriptions.Item label="组长">{result.leaderName}</Descriptions.Item>
            <Descriptions.Item label="机关">{result.orgName || '—'}</Descriptions.Item>
            <Descriptions.Item label="已加入">
              {result.usedCount ?? 1}
              {result.maxUses ? ` / ${result.maxUses}` : ''} 人
            </Descriptions.Item>
            <Descriptions.Item label="本机名册">
              已把你的个人资料同步到组长端人员名册
            </Descriptions.Item>
          </Descriptions>
        </Space>
      ) : (
        <Space direction="vertical" size={12} style={{ width: '100%' }}>
          <Alert
            type="info"
            showIcon
            message="向组长索取「地址 + 邀请码」，加入后你的个人资料会自动进入组长的人员名册，项目与分工信息也会同步到本机。"
          />
          <Space.Compact block>
            <Input
              placeholder="组长地址，如 192.168.1.10:7830"
              value={host}
              onChange={(e) => {
                setHost(e.target.value);
                setProbed(null);
              }}
            />
            <Input
              placeholder="邀请码"
              value={code}
              onChange={(e) => {
                setCode(e.target.value.toUpperCase());
                setProbed(null);
              }}
              style={{ width: 180, fontFamily: 'monospace', letterSpacing: 2 }}
            />
          </Space.Compact>
          {probed && (
            <Typography.Text type="success" style={{ fontSize: 12 }}>
              已连接：{probed.orgName || '（机关名未设置）'} 组长 {probed.leaderName}
            </Typography.Text>
          )}

          <Typography.Title level={5} style={{ fontSize: 13, margin: 0 }}>
            我的个人资料（将同步给组长）
          </Typography.Title>
          <Form form={form} layout="vertical" size="small" initialValues={initial} style={{ marginBottom: 0 }}>
            <Space wrap size={8}>
              <Form.Item name="name" label="姓名" rules={[{ required: true, message: '请填写姓名' }]}>
                <Input style={{ width: 120 }} />
              </Form.Item>
              <Form.Item name="gender" label="性别">
                <Select
                  style={{ width: 80 }}
                  options={[
                    { value: '男', label: '男' },
                    { value: '女', label: '女' },
                  ]}
                />
              </Form.Item>
              <Form.Item name="department" label="部门">
                <Input style={{ width: 160 }} />
              </Form.Item>
              <Form.Item name="title" label="职务">
                <Input style={{ width: 140 }} />
              </Form.Item>
              <Form.Item name="qualification" label="专业资格">
                <Input style={{ width: 140 }} placeholder="如 高级审计师" />
              </Form.Item>
              <Form.Item name="code" label="工号">
                <Input style={{ width: 120 }} />
              </Form.Item>
              <Form.Item name="phone" label="电话">
                <Input style={{ width: 140 }} placeholder="建议填写，便于组长端匹配名册" />
              </Form.Item>
              <Form.Item name="email" label="邮箱">
                <Input style={{ width: 160 }} />
              </Form.Item>
              <Form.Item name="capableRoles" label="可担任角色">
                <Select mode="multiple" style={{ minWidth: 220 }} options={roleOptions} placeholder="可多选" />
              </Form.Item>
            </Space>
          </Form>
        </Space>
      )}
    </Modal>
  );
}
