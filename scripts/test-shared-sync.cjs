/**
 * 成员端「组长快照 → 本机只读副本」的回归测试。
 *
 * 覆盖之前线上出现的两个问题：
 * 1. 项目同步了，审计组没同步（resp.group 落库丢失 / 组 id 没落）；
 * 2. 刷新时把本机已填、尚未推送的进度覆盖掉。
 *
 * 跑法：见文件末尾（先 esbuild 打包 src/utils/sharedSync.ts）。
 */
const assert = require('node:assert');
const { applyRemoteSnapshot } = require('/tmp/shared-sync.cjs');

function makeStore(projects = [], groups = []) {
  const log = [];
  return {
    log,
    projects,
    groups,
    addProject: (p) => log.push({ op: 'addProject', p }),
    updateProject: (id, patch) => log.push({ op: 'updateProject', id, patch }),
    addGroup: (g) => log.push({ op: 'addGroup', g }),
    updateGroup: (id, patch) => log.push({ op: 'updateGroup', id, patch }),
  };
}

const meta = {
  host: '192.168.1.10:7830',
  code: 'ABCD2345',
  memberToken: 'TOKEN123',
  leaderName: '陈志远',
  orgName: '某市审计局',
  joinedAt: '2026-11-13 09:00',
  selfAuditorId: 'au_local_1',
};

const project = {
  id: 'p1',
  code: '2026-A01',
  name: '财政局预算执行审计',
  auditedUnit: '市财政局',
  auditType: '预算执行审计',
  periodStart: '2026-03-01',
  periodEnd: '2026-04-30',
  status: '实施中',
  progress: 40,
  auditedTarget: '',
};

const group = {
  id: 'g1',
  name: '预算执行审计组',
  projectId: 'p1',
  projectName: '财政局预算执行审计',
  leaderId: 'u1',
  leaderName: '陈志远',
  memberCount: 2,
  status: '已成立',
  establishDate: '2026-03-01',
  planEndDate: '2026-04-30',
  location: '市财政局 3 楼',
  members: [
    {
      memberId: 'u1',
      auditor: { id: 'u1', name: '陈志远' },
      role: '审计组长',
      duty: '',
      responsibleItems: ['部门预算编制'],
      joinDate: '2026-03-01',
      onSite: true,
    },
    {
      memberId: 'au_leader_side_9',
      auditor: { id: 'au_leader_side_9', name: '李文静' },
      role: '审计员',
      duty: '预算执行',
      responsibleItems: ['部门预算编制', '专项资金'],
      joinDate: '2026-03-02',
      onSite: true,
    },
  ],
};

/* ---------- 用例 1：首次加入，本地空库，应落项目 + 组 ---------- */
{
  const store = makeStore();
  const res = applyRemoteSnapshot({
    resp: {
      ok: true,
      auditorId: 'au_leader_side_9',
      created: true,
      memberAdded: true,
      project,
      group,
      leaderName: '陈志远',
      orgName: '某市审计局',
      serverTime: '2026-11-13 09:00:00',
      memberToken: 'TOKEN123',
    },
    meta,
    myName: '李文静',
    ...store,
    projects: [],
    groups: [],
  });

  const addP = store.log.find((x) => x.op === 'addProject');
  const addG = store.log.find((x) => x.op === 'addGroup');
  assert.ok(addP, '应落项目');
  assert.ok(addG, '应落审计组（这是「审计组台账为空」的回归点）');
  assert.strictEqual(addG.g.id, 'g1');
  assert.strictEqual(addG.g.shared.memberToken, 'TOKEN123');
  assert.strictEqual(addG.g.memberCount, 2);
  const me = addG.g.members.find((m) => m.auditor.name === '李文静');
  assert.strictEqual(me.memberId, 'au_local_1', '组内的「我」应映射到本机名册 id');
  assert.strictEqual(me.auditor.id, 'au_local_1');
  assert.strictEqual(res.groupId, 'g1');
  assert.strictEqual(res.memberAdded, true);
  // 项目应在组之前写入，否则 groupCount 会被 addProject 的 0 覆盖
  assert.ok(
    store.log.findIndex((x) => x.op === 'addProject') <
      store.log.findIndex((x) => x.op === 'addGroup'),
    '必须先写项目、再写组',
  );
}

/* ---------- 用例 2：组长还没建组 → 只落项目，不产生空组 ---------- */
{
  const store = makeStore();
  const res = applyRemoteSnapshot({
    resp: {
      ok: true,
      auditorId: 'au_leader_side_9',
      created: true,
      memberAdded: false,
      project,
      group: null,
      leaderName: '陈志远',
      orgName: '',
      serverTime: '',
    },
    meta,
    ...store,
    projects: [],
    groups: [],
  });
  assert.ok(store.log.some((x) => x.op === 'addProject'));
  assert.ok(!store.log.some((x) => x.op === 'addGroup'), '没有组时不该造一个空组');
  assert.strictEqual(res.groupId, null);
}

/* ---------- 用例 3：本机已有组与本机未推送的进度 → 必须保留 ---------- */
{
  const localGroup = {
    ...group,
    shared: { ...meta },
    members: [
      group.members[0],
      {
        ...group.members[1],
        memberId: 'au_local_1',
        auditor: { ...group.members[1].auditor, id: 'au_local_1' },
        progress: [{ item: '专项资金', percent: 30, note: '本机草稿', updatedAt: '2026-11-12 18:00' }],
      },
    ],
  };
  const store = makeStore([{ ...project, groupCount: 1, docCount: 2, issueCount: 1 }], [localGroup]);
  applyRemoteSnapshot({
    resp: {
      ok: true,
      auditorId: 'au_leader_side_9',
      created: false,
      memberAdded: false,
      project: { ...project, groupCount: 9 }, // 组长电脑上的计数，不应覆盖本机
      group, // 远端组里我的进度还是空的
      leaderName: '陈志远',
      orgName: '某市审计局',
      serverTime: '',
      rev: 3,
    },
    meta,
    myName: '李文静',
    ...store,
    projects: [{ ...project, groupCount: 1, docCount: 2, issueCount: 1 }],
    groups: [localGroup],
  });

  const updG = store.log.find((x) => x.op === 'updateGroup');
  assert.ok(updG, '已有组应走 updateGroup');
  const me = updG.patch.members.find((m) => m.memberId === 'au_local_1');
  assert.ok(me.progress && me.progress.length === 1, '本机未推送的进度不能被覆盖');
  assert.strictEqual(me.progress[0].percent, 30);

  const updP = store.log.find((x) => x.op === 'updateProject');
  assert.ok(updP);
  assert.ok(!('groupCount' in updP.patch), 'groupCount 不应被远端快照覆盖');
  assert.strictEqual(updP.patch.shared.lastSyncAt !== undefined, true);
}

console.log('sharedSync 回归测试全部通过（3 组用例）');
