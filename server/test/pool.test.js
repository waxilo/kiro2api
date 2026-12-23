// 云池服务核心行为：主设备 / 从设备 / 绑定审批 / 移除后 401 / ping 续签（social + IdC）/
// 失败冷却 / 管理接口 / HTTP 路由。
// 跑法：node --test test/*.test.js（或 npm test）
import test from 'node:test';
import assert from 'node:assert/strict';

import { createDatabase } from '../src/db.js';
import { ensureSchema } from '../src/schema.js';
import worker from '../src/index.js';
import {
  addItems,
  approveDevice,
  createPool,
  deletePool,
  fetchPool,
  joinPool,
  listPoolDevices,
  markItemsInvalid,
  normalizeItem,
  normalizeRemark,
  normalizeRemove,
  contributeItems,
  pingPool,
  removeDevice,
  removeItems,
  resolveAccess,
  setDeviceRemark,
  sha256Hex,
} from '../src/pool.js';

const T0 = Date.parse('2026-12-23T08:00:00.000Z');

function freshDb() {
  const db = createDatabase(':memory:');
  ensureSchema(db);
  return db;
}

function iso(ms) {
  return new Date(ms).toISOString();
}

/** social 登录账号；默认 T0 时还剩 2 小时（不算临近过期） */
function socialItem(overrides = {}) {
  return {
    key: 'alice@example.com',
    label: 'alice@example.com',
    email: 'alice@example.com',
    token: {
      accessToken: 'AT-1',
      refreshToken: 'RT-1',
      expiresAt: iso(T0 + 2 * 3600_000),
      authMethod: 'social',
      provider: 'BuilderId',
      region: 'us-east-1',
      profileArn: 'arn:aws:codewhisperer:us-east-1:123:profile/AAA',
      cachePath: '/Users/alice/.aws/sso/cache/kiro-auth-token.json',
    },
    ...overrides,
  };
}

function idcItem(overrides = {}) {
  return {
    key: 'bob@corp.example',
    email: 'bob@corp.example',
    token: {
      accessToken: 'AT-IDC',
      refreshToken: 'RT-IDC',
      expiresAt: iso(T0 + 10 * 60_000),
      authMethod: 'IdC',
      provider: 'Enterprise',
      region: 'eu-west-1',
      clientIdHash: 'ab12cd34',
    },
    registration: {
      clientId: 'cid',
      clientSecret: 'csecret',
      expiresAt: iso(T0 + 10 * 24 * 3600_000),
    },
    ...overrides,
  };
}

function joinAndApprove(db, uuid, deviceId = 'dev-1', name = 'Mac') {
  joinPool(db, uuid, { deviceId, deviceName: name }, `kiro2api:${deviceId}`, T0);
  approveDevice(db, uuid, deviceId, 'master', T0);
}

async function call(env, method, path, body, headers = {}) {
  const init = { method, headers: { ...headers } };
  if (body !== undefined) {
    init.headers['content-type'] = 'application/json';
    init.body = typeof body === 'string' ? body : JSON.stringify(body);
  }
  const res = await worker.fetch(new Request(`http://pool.test${path}`, init), env);
  const text = await res.text();
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    parsed = text;
  }
  return { status: res.status, body: parsed };
}

function freshEnv(db = freshDb()) {
  return { DB: db };
}

// ── 条目规范化 ────────────────────────────────────────────────────────────

test('normalizeItem: 从完整 token 派生扁平字段，并去掉本机 cachePath', () => {
  const item = normalizeItem(socialItem());
  assert.equal(item.key, 'alice@example.com');
  assert.equal(item.access_token, 'AT-1');
  assert.equal(item.refresh_token, 'RT-1');
  assert.equal(item.auth_method, 'social');
  assert.equal(item.provider, 'BuilderId');
  assert.equal(item.region, 'us-east-1');
  assert.equal(item.token.cachePath, undefined);
  assert.equal(item.token.refreshToken, 'RT-1');
});

test('normalizeItem: IdC 注册文件原样保留（云端续签要用）', () => {
  const item = normalizeItem(idcItem());
  assert.equal(item.registration.clientId, 'cid');
  assert.equal(item.registration.clientSecret, 'csecret');
  assert.equal(item.rt_expires_at, T0 + 10 * 24 * 3600_000);
});

test('normalizeItem: 两个 token 都没有 → 丢弃；key 缺失时按 email / profileArn 兜底', () => {
  assert.equal(normalizeItem({ key: 'x', email: 'x@y' }), null);
  assert.equal(normalizeItem({ access_token: 'AT', email: 'Bob@Example.com' }).key, 'bob@example.com');
  assert.equal(
    normalizeItem({ access_token: 'AT', profile_arn: 'arn:aws:profile/XYZ' }).key,
    'arn:aws:profile/XYZ'
  );
  assert.equal(normalizeItem({ access_token: 'AT' }), null, '没有任何身份锚点 → 丢弃');
});

test('normalizeItem: 扁平形态也能补出 token JSON', () => {
  const item = normalizeItem({
    key: 'flat',
    access_token: 'AT-F',
    refresh_token: 'RT-F',
    auth_method: 'social',
    region: 'us-east-1',
    expires_at: T0,
  });
  assert.equal(item.token.accessToken, 'AT-F');
  assert.equal(item.token.refreshToken, 'RT-F');
  assert.equal(item.token.authMethod, 'social');
  assert.equal(item.token.expiresAt, iso(T0));
});

test('normalizeRemove: 去重去空；非数组 / 非字符串 / 超长拒绝', () => {
  assert.deepEqual(normalizeRemove(undefined), []);
  assert.deepEqual(normalizeRemove([' a ', 'a', '']), ['a']);
  assert.throws(() => normalizeRemove('a'));
  assert.throws(() => normalizeRemove([1]));
  assert.throws(() => normalizeRemove(['x'.repeat(201)]));
});

// ── 建池 / 取件 / 删除 ────────────────────────────────────────────────────

test('createPool: 颁发 uuid 与 masterToken，库里只存 masterToken 的 SHA-256', () => {
  const db = freshDb();
  const created = createPool(db, [socialItem(), idcItem()], 'tester', T0, {
    deviceId: 'master-1',
    deviceName: '主 Mac',
  });
  assert.match(created.uuid, /^[0-9a-f-]{36}$/);
  assert.match(created.masterToken, /^[0-9a-f]{64}$/);
  assert.equal(created.version, 0);
  assert.equal(created.count, 2);

  const row = db
    .prepare('SELECT master_hash, master_device, master_name FROM pools WHERE uuid = ?')
    .get(created.uuid);
  assert.equal(row.master_hash, sha256Hex(created.masterToken));
  assert.notEqual(row.master_hash, created.masterToken, '不存明文令牌');
  assert.equal(row.master_device, 'master-1');
  assert.equal(row.master_name, '主 Mac');

  const got = fetchPool(db, created.uuid, 'tester', T0);
  assert.equal(got.kind, 'ok');
  assert.equal(got.version, 0);
  assert.deepEqual(
    got.items.map((i) => i.key),
    ['alice@example.com', 'bob@corp.example']
  );
  assert.equal(fetchPool(db, '00000000-0000-0000-0000-000000000000', 'tester', T0).kind, 'gone');
});

test('deletePool: 删除后取件与 ping 都是 gone，重复删除也是 gone', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0);
  assert.equal(deletePool(db, uuid, 'tester', T0).kind, 'ok');
  assert.equal(fetchPool(db, uuid, 'tester', T0).kind, 'gone');
  assert.equal(deletePool(db, uuid, 'tester', T0).kind, 'gone');
});

// ── 主从鉴权 ──────────────────────────────────────────────────────────────

test('resolveAccess: 主设备令牌 / 从设备三态 / 无凭据各自的结果', () => {
  const db = freshDb();
  const { uuid, masterToken } = createPool(db, [socialItem()], 'tester', T0);
  const other = createPool(db, [socialItem()], 'tester', T0);

  assert.equal(resolveAccess(db, uuid, masterToken, '').kind, 'master');
  assert.equal(resolveAccess(db, uuid, 'wrong-token', '').error, 'unauthorized');
  assert.equal(resolveAccess(db, uuid, '', '').error, 'unauthorized');
  assert.equal(resolveAccess(db, uuid, other.masterToken, 'dev-x').error, 'device_not_registered');

  joinPool(db, uuid, { deviceId: 'dev-1', deviceName: 'Mac' }, 'kiro2api:dev-1', T0);
  assert.equal(resolveAccess(db, uuid, '', 'dev-1').error, 'pending_approval');

  approveDevice(db, uuid, 'dev-1', 'master', T0);
  assert.equal(resolveAccess(db, uuid, '', 'dev-1').kind, 'device');

  removeDevice(db, uuid, 'dev-1', 'master', T0);
  assert.equal(resolveAccess(db, uuid, '', 'dev-1').error, 'device_removed');
  assert.equal(resolveAccess(db, uuid, masterToken, 'dev-1').kind, 'master', '主设备令牌不受影响');

  assert.equal(resolveAccess(db, '00000000-0000-0000-0000-000000000000', masterToken, '').kind, 'gone');
});

test('join / approve / remove: 审批流转与设备列表', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0, {
    deviceId: 'm',
    deviceName: '主设备',
  });

  const first = joinPool(db, uuid, { deviceId: 'dev-1', deviceName: '书房 Mac' }, 'kiro2api:dev-1', T0);
  assert.equal(first.kind, 'pending');
  assert.equal(first.device.status, 'pending');

  const again = joinPool(db, uuid, { deviceId: 'dev-1', deviceName: '书房 Mac 2' }, 'kiro2api:dev-1', T0 + 1);
  assert.equal(again.kind, 'pending');
  assert.equal(again.device.name, '书房 Mac 2');

  const approved = approveDevice(db, uuid, 'dev-1', 'master', T0 + 2);
  assert.equal(approved.kind, 'ok');
  assert.equal(approved.device.status, 'approved');
  assert.equal(approved.device.approvedAt, T0 + 2);

  const listed = listPoolDevices(db, uuid);
  assert.deepEqual(listed.master, { deviceId: 'm', name: '主设备' });
  assert.equal(listed.devices.length, 1);
  assert.equal(listed.devices[0].status, 'approved');

  const afterApprove = joinPool(
    db,
    uuid,
    { deviceId: 'dev-1', deviceName: '书房 Mac 2' },
    'kiro2api:dev-1',
    T0 + 3
  );
  assert.equal(afterApprove.kind, 'approved');

  const removed = removeDevice(db, uuid, 'dev-1', 'master', T0 + 4);
  assert.equal(removed.kind, 'ok');
  assert.equal(removed.device.status, 'removed');
  assert.equal(removed.device.removedAt, T0 + 4);

  const rejoin = joinPool(
    db,
    uuid,
    { deviceId: 'dev-1', deviceName: '书房 Mac 2' },
    'kiro2api:dev-1',
    T0 + 5
  );
  assert.equal(rejoin.kind, 'removed', '被移除的设备重新申请仍是 removed，需主设备重新同意');

  const restored = approveDevice(db, uuid, 'dev-1', 'master', T0 + 6);
  assert.equal(restored.device.status, 'approved');
  assert.equal(restored.device.removedAt, null);
  assert.equal(listPoolDevices(db, uuid).devices[0].status, 'approved');

  assert.equal(joinPool(db, uuid, { deviceId: '', deviceName: 'x' }, 'x', T0).kind, 'bad_device');
  assert.equal(joinPool(db, uuid, { deviceId: '../etc', deviceName: 'x' }, 'x', T0).kind, 'bad_device');
  assert.equal(approveDevice(db, uuid, 'nobody', 'master', T0).kind, 'not_found');
  assert.equal(removeDevice(db, uuid, 'nobody', 'master', T0).kind, 'not_found');
});

// ── ping：纯读取，不续签 ──────────────────────────────────────────────────

test('ping: 只读返回整池令牌，不请求上游、不改版本号、不写续签标记', async (t) => {
  const db = freshDb();
  // 到期时间已过：以前这里会触发服务端续签，现在服务端完全不碰上游
  const expired = {
    ...socialItem(),
    token: { ...socialItem().token, expiresAt: iso(T0 - 1000) },
  };
  const { uuid } = createPool(db, [expired], 'tester', T0);
  const calls = [];
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    calls.push({ url: String(url), init });
    throw new Error('服务端不应请求上游');
  });

  const res = pingPool(db, uuid, 'tester', T0);
  assert.equal(res.kind, 'ok');
  assert.equal(calls.length, 0);
  assert.equal(res.version, 0);
  assert.equal(res.items[0].access_token, 'AT-1');
  assert.equal(res.items[0].refresh_token, 'RT-1');
  assert.equal(res.items[0].refresh_error, undefined);
  assert.equal(res.items[0].refresh_after, undefined);

  // 池内没有变化：再 ping 一次版本号仍然不变
  const again = pingPool(db, uuid, 'tester', T0 + 60_000);
  assert.equal(again.version, 0);
  assert.equal(again.items[0].expires_at, T0 - 1000, '令牌原样返回，服务端不去动它');
});

test('ping: 从设备 ping 会刷新 last_seen_at', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0);
  joinAndApprove(db, uuid, 'dev-1');
  pingPool(db, uuid, 'kiro2api:dev-1', T0 + 5000, { deviceId: 'dev-1' });
  const dev = listPoolDevices(db, uuid).devices[0];
  assert.equal(dev.lastSeenAt, T0 + 5000);
});

// ── 主设备管理云端账号 ────────────────────────────────────────────────────

test('addItems / removeItems: 主设备增删云端账号，版本随变化 +1', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0);

  const added = addItems(db, uuid, [idcItem()], 'master', T0 + 1);
  assert.equal(added.kind, 'ok');
  assert.equal(added.count, 1);
  assert.equal(added.version, 1);
  assert.deepEqual(
    fetchPool(db, uuid, 'master', T0 + 1).items.map((i) => i.key),
    ['alice@example.com', 'bob@corp.example']
  );

  // upsert：同 key 覆盖
  const updated = addItems(
    db,
    uuid,
    [{ ...socialItem(), token: { ...socialItem().token, accessToken: 'AT-NEW' } }],
    'master',
    T0 + 2
  );
  assert.equal(updated.version, 2);
  assert.equal(
    fetchPool(db, uuid, 'master', T0 + 2).items.find((i) => i.key === 'alice@example.com').access_token,
    'AT-NEW'
  );

  const removed = removeItems(db, uuid, ['alice@example.com', '不存在'], 'master', T0 + 3);
  assert.equal(removed.removed, 1);
  assert.equal(removed.version, 3);
  assert.deepEqual(fetchPool(db, uuid, 'master', T0 + 3).items.map((i) => i.key), ['bob@corp.example']);

  const noop = removeItems(db, uuid, ['不存在'], 'master', T0 + 4);
  assert.equal(noop.removed, 0);
  assert.equal(noop.version, 3, '没删到东西时版本号不变');

  assert.equal(addItems(db, uuid, [], 'master', T0 + 5).kind, 'empty');
  assert.equal(
    addItems(db, '00000000-0000-0000-0000-000000000000', [socialItem()], 'master', T0).kind,
    'gone'
  );
});

// ── HTTP 路由 ─────────────────────────────────────────────────────────────

test('HTTP: /v1/health 只回 ok 与服务器时间（不再有续签参数），方法不对 405', async () => {
  const env = freshEnv();
  const ok = await call(env, 'GET', '/v1/health');
  assert.equal(ok.status, 200);
  assert.equal(ok.body.ok, true);
  assert.equal(typeof ok.body.now, 'number');
  assert.equal(ok.body.refresh_skew_ms, undefined);
  assert.equal(ok.body.refresh_cooldown_ms, undefined);
  assert.equal((await call(env, 'POST', '/v1/health')).status, 405);
});

test('HTTP: 主设备建池 → 从设备申请（pending 401）→ 主设备同意 → ping 200 → 移除 → ping 401', async () => {
  const env = freshEnv();
  const created = await call(env, 'POST', '/v1/pool', {
    items: [socialItem()],
    deviceId: 'master-1',
    deviceName: '主 Mac',
    actor: 'host-a',
  });
  assert.equal(created.status, 201);
  assert.equal(created.body.count, 1);
  assert.match(created.body.masterToken, /^[0-9a-f]{64}$/);
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };
  const device = { 'x-pool-device': 'dev-b' };

  // 没带任何凭据：ping 401
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/ping`, {})).status, 401);
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/ping`, {})).body.error, 'unauthorized');
  // GET 也要凭据
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}`)).status, 401);

  // 主设备 ping：200，只读返回当前令牌（不再有 refreshed / errors）
  const masterPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'master' }, master);
  assert.equal(masterPing.status, 200);
  assert.equal(masterPing.body.pong, true);
  assert.equal(masterPing.body.role, 'master');
  assert.equal(masterPing.body.version, 0);
  assert.equal(masterPing.body.refreshed, undefined);
  assert.equal(masterPing.body.errors, undefined);
  assert.equal(masterPing.body.items[0].access_token, 'AT-1');

  // 从设备申请绑定 → 202 pending
  const joined = await call(env, 'POST', `/v1/pool/${uuid}/join`, {
    deviceId: 'dev-b',
    deviceName: '书房 Mac',
    actor: 'kiro2api:dev-b',
  });
  assert.equal(joined.status, 202);
  assert.equal(joined.body.status, 'pending');

  // 未同意前 ping → 401 pending_approval
  const pendingPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-b' }, device);
  assert.equal(pendingPing.status, 401);
  assert.equal(pendingPing.body.error, 'pending_approval');

  // 主设备查看待审批设备
  const listed = await call(env, 'GET', `/v1/pool/${uuid}/devices`, undefined, master);
  assert.equal(listed.status, 200);
  assert.deepEqual(listed.body.master, { deviceId: 'master-1', name: '主 Mac' });
  assert.equal(listed.body.devices.length, 1);
  assert.equal(listed.body.devices[0].status, 'pending');

  // 从设备不能调管理接口
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}/devices`, undefined, device)).status, 401);
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/approve`, {}, device)).body.error,
    'master_required'
  );

  // 主设备同意 → 从设备 ping 200
  const approved = await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/approve`, {}, master);
  assert.equal(approved.status, 200);
  assert.equal(approved.body.device.status, 'approved');
  const devicePing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-b' }, device);
  assert.equal(devicePing.status, 200);
  assert.equal(devicePing.body.role, 'device');
  assert.equal(devicePing.body.items[0].access_token, 'AT-1');

  // 主设备在本机续签后把新令牌 upsert 回云池 → 从设备下一轮 ping 拿到新令牌
  const renewed = {
    ...socialItem(),
    token: {
      ...socialItem().token,
      accessToken: 'AT-HTTP-2',
      refreshToken: 'RT-HTTP-2',
      expiresAt: iso(Date.now() + 3600_000),
    },
  };
  const uploaded = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [renewed] }, master);
  assert.equal(uploaded.status, 200);
  assert.equal(uploaded.body.version, 1);
  const devicePing2 = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-b' }, device);
  assert.equal(devicePing2.status, 200);
  assert.equal(devicePing2.body.items[0].access_token, 'AT-HTTP-2');
  assert.equal(devicePing2.body.items[0].refresh_token, 'RT-HTTP-2');

  // 主设备移除 → 从设备下一次 ping 401 device_removed
  const removed = await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/remove`, {}, master);
  assert.equal(removed.status, 200);
  assert.equal(removed.body.device.status, 'removed');
  const removedPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-b' }, device);
  assert.equal(removedPing.status, 401);
  assert.equal(removedPing.body.error, 'device_removed');
  // 被移除设备重新申请绑定也是 401
  const rejoin = await call(env, 'POST', `/v1/pool/${uuid}/join`, {
    deviceId: 'dev-b',
    deviceName: '书房 Mac',
  });
  assert.equal(rejoin.status, 401);
  assert.equal(rejoin.body.error, 'device_removed');
  // 主设备仍可正常 ping 与取件
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}`, undefined, master)).status, 200);

  // 列表里能看到 removed 记录
  const after = await call(env, 'GET', `/v1/pool/${uuid}/devices`, undefined, master);
  assert.equal(after.body.devices[0].status, 'removed');
});

test('HTTP: 主设备管理账号增删；非主设备 401 master_required；删池仅主设备', async () => {
  const env = freshEnv();
  const created = await call(env, 'POST', '/v1/pool', { items: [socialItem()] });
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };

  // 从设备
  await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'dev-1', deviceName: 'Mac' });
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-1/approve`, {}, master);
  const device = { 'x-pool-device': 'dev-1' };

  // 从设备不能覆盖主设备手上的有效条目（409 冲突），管理接口仍 401
  const conflict = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [renewedSocial('AT-X')] }, device);
  assert.equal(conflict.status, 409);
  assert.equal(conflict.body.error, 'item_conflict');
  assert.deepEqual(conflict.body.keys, ['alice@example.com']);
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/items/remove`, { keys: ['alice@example.com'] }, device)).status,
    401
  );
  assert.equal((await call(env, 'DELETE', `/v1/pool/${uuid}`, undefined, device)).status, 401);
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-1/remove`, {}, device)).status, 401);

  // 主设备添加账号 → 从设备 ping 能看到
  const added = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [idcItem()] }, master);
  assert.equal(added.status, 200);
  assert.equal(added.body.count, 1);
  const ping = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-1' }, device);
  assert.equal(ping.status, 200);
  assert.deepEqual(
    ping.body.items.map((i) => i.key),
    ['alice@example.com', 'bob@corp.example']
  );

  // 主设备删账号 → 从设备下一轮 ping 看不到
  const removed = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items/remove`,
    { keys: ['alice@example.com'] },
    master
  );
  assert.equal(removed.status, 200);
  assert.equal(removed.body.removed, 1);
  const ping2 = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-1' }, device);
  assert.deepEqual(ping2.body.items.map((i) => i.key), ['bob@corp.example']);

  // 主设备删池 → 之后所有人 404 gone
  const deleted = await call(env, 'DELETE', `/v1/pool/${uuid}`, undefined, master);
  assert.equal(deleted.status, 200);
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}`, undefined, master)).status, 404);
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, device)).body.error, 'gone');
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, master)).status, 404);
});

test('HTTP: 入参校验（bad uuid / bad json / bad item / bad device / 方法不对）', async () => {
  const env = freshEnv();
  assert.equal((await call(env, 'POST', '/v1/pool', '{')).status, 400);
  assert.equal((await call(env, 'GET', '/v1/pool')).status, 405);
  assert.equal(
    (await call(env, 'POST', '/v1/pool', { items: [{ key: 'x'.repeat(201), access_token: 'A' }] })).body
      .error,
    'bad_item'
  );
  assert.equal((await call(env, 'GET', '/v1/pool/not-a-uuid')).body.error, 'bad_uuid');

  const created = await call(env, 'POST', '/v1/pool', {
    items: [
      {
        key: 'k',
        access_token: 'A',
        refresh_token: 'R',
        auth_method: 'social',
        expires_at: iso(Date.now() + 10 * 3600_000),
      },
    ],
  });
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };

  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'x/y', deviceName: 'bad' })).body.error,
    'bad_device'
  );
  assert.equal((await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceName: 'no id' })).status, 400);
  assert.equal((await call(env, 'PUT', `/v1/pool/${uuid}`, { version: 0, items: [] }, master)).status, 405);
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}/ping`, undefined, master)).status, 405);
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [] }, master)).body.error,
    'bad_item'
  );
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/items/remove`, { keys: 'nope' }, master)).body.error,
    'bad_keys'
  );
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/devices/nobody/approve`, {}, master)).status,
    404
  );
  assert.equal((await call(env, 'GET', `/v1/pool/${uuid}/unknown`, undefined, master)).status, 404);
  assert.equal((await call(env, 'GET', '/v2/pool')).status, 404);
});

test('normalizeRemark: 去控制字符、折叠空白、截断上限；空串表示清空', () => {
  assert.equal(normalizeRemark('  张三的 MacBook  '), '张三的 MacBook');
  assert.equal(normalizeRemark('a\nb\tc'), 'a b c');
  assert.equal(normalizeRemark(null), '');
  assert.equal(normalizeRemark('x'.repeat(200)).length, 120);
});

test('设备备注与设备目录：主设备写备注，从设备 ping 能看主设备与自己的名称', async () => {
  const env = freshEnv();
  const created = await call(env, 'POST', '/v1/pool', {
    items: [socialItem()],
    deviceId: 'master-1',
    deviceName: '主 Mac',
  });
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };
  const devB = { 'x-pool-device': 'dev-b' };
  const devC = { 'x-pool-device': 'dev-c' };

  // 申请阶段：join 202 响应就带上主设备身份
  const joinedB = await call(env, 'POST', `/v1/pool/${uuid}/join`, {
    deviceId: 'dev-b',
    deviceName: '书房 Mac',
  });
  assert.equal(joinedB.status, 202);
  assert.deepEqual(joinedB.body.master, { deviceId: 'master-1', name: '主 Mac' });
  const joinedC = await call(env, 'POST', `/v1/pool/${uuid}/join`, {
    deviceId: 'dev-c',
    deviceName: '办公室 PC',
  });
  assert.equal(joinedC.status, 202);

  // 等待审批的从设备 ping 401 也带主设备身份
  const pendingPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, devC);
  assert.equal(pendingPing.status, 401);
  assert.equal(pendingPing.body.error, 'pending_approval');
  assert.deepEqual(pendingPing.body.master, { deviceId: 'master-1', name: '主 Mac' });

  // 未审批也能先写备注（主设备管理用）
  const remarkC = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/devices/dev-c/remark`,
    { remark: '办公室那台' },
    master
  );
  assert.equal(remarkC.status, 200);
  assert.equal(remarkC.body.device.remark, '办公室那台');
  assert.equal(remarkC.body.device.status, 'pending');

  // 同意 dev-b，再写备注（带换行的输入会被规范化）
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/approve`, {}, master);
  const remarkB = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/devices/dev-b/remark`,
    { remark: '  张三的 MacBook\n' },
    master
  );
  assert.equal(remarkB.status, 200);
  assert.equal(remarkB.body.device.remark, '张三的 MacBook');

  // 从设备 ping 200：目录含主设备 + 已同意从设备（带备注），不含待审批 / 已移除
  const ping = await call(env, 'POST', `/v1/pool/${uuid}/ping`, { actor: 'kiro2api:dev-b' }, devB);
  assert.equal(ping.status, 200);
  assert.deepEqual(ping.body.master, { deviceId: 'master-1', name: '主 Mac' });
  assert.deepEqual(ping.body.devices, [
    { deviceId: 'master-1', name: '主 Mac', remark: '', role: 'master' },
    { deviceId: 'dev-b', name: '书房 Mac', remark: '张三的 MacBook', role: 'device' },
  ]);

  // 主设备 ping 也拿到同一份目录
  const masterPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, master);
  assert.deepEqual(masterPing.body.devices, ping.body.devices);

  // 设备列表（主设备管理页）带全部状态与备注
  const listed = await call(env, 'GET', `/v1/pool/${uuid}/devices`, undefined, master);
  const byId = Object.fromEntries(listed.body.devices.map((d) => [d.deviceId, d]));
  assert.equal(byId['dev-b'].remark, '张三的 MacBook');
  assert.equal(byId['dev-c'].remark, '办公室那台');
  assert.equal(byId['dev-c'].status, 'pending');

  // 移除 dev-b 后它从目录消失
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/remove`, {}, master);
  const listedAfter = await call(env, 'GET', `/v1/pool/${uuid}/devices`, undefined, master);
  assert.equal(listedAfter.body.devices.find((d) => d.deviceId === 'dev-b').remark, '张三的 MacBook');
  // 清空备注
  const cleared = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/devices/dev-c/remark`,
    { remark: '   ' },
    master
  );
  assert.equal(cleared.status, 200);
  assert.equal(cleared.body.device.remark, '');

  // 权限与入参
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-c/approve`, {}, master);
  assert.equal(
    (
      await call(
        env,
        'POST',
        `/v1/pool/${uuid}/devices/dev-c/remark`,
        { remark: 'nope' },
        devC
      )
    ).body.error,
    'master_required'
  );
  assert.equal(
    (await call(env, 'POST', `/v1/pool/${uuid}/devices/nobody/remark`, { remark: 'x' }, master))
      .body.error,
    'device_not_found'
  );
  assert.equal(
    (await call(env, 'GET', `/v1/pool/${uuid}/devices/dev-c/remark`, undefined, master)).status,
    405
  );
});

test('setDeviceRemark: 不存在 / 非法 deviceId / 池不存在', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0);
  assert.equal(setDeviceRemark(db, uuid, 'bad id', 'x', 't', T0).kind, 'bad_device');
  assert.equal(setDeviceRemark(db, uuid, 'nobody', 'x', 't', T0).kind, 'not_found');
  assert.equal(
    setDeviceRemark(db, '00000000-0000-0000-0000-000000000000', 'dev-1', 'x', 't', T0).kind,
    'gone'
  );
});


// ── 令牌不可用标记（客户端用云端令牌触发 401） ─────────────────────────────

function renewedSocial(accessToken, refreshToken = 'RT-2') {
  return socialItem({
    token: {
      ...socialItem().token,
      accessToken,
      refreshToken,
      expiresAt: iso(T0 + 6 * 3600_000),
    },
  });
}

test('markItemsInvalid: 只存哈希、只标当前那条令牌、过期报告不误伤新令牌', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem()], 'tester', T0);

  // 云端是 AT-1，却上报 AT-OLD 401：属于过期报告，不标
  const stale = markItemsInvalid(db, uuid, [{ key: 'alice@example.com', access_token: 'AT-OLD' }], 'dev-b', T0 + 1000);
  assert.equal(stale.kind, 'ok');
  assert.equal(stale.marked, 0);
  assert.equal(stale.results[0].result, 'stale');
  assert.equal(fetchPool(db, uuid, 't', T0).items[0].invalid, false);

  // 上报当前 AT-1 → 标记不可用
  const marked = markItemsInvalid(db, uuid, [{ key: 'alice@example.com', access_token: 'AT-1' }], 'kiro2api:dev-b', T0 + 2000);
  assert.equal(marked.marked, 1);
  assert.equal(marked.version, 1);
  assert.equal(marked.results[0].result, 'marked');
  const item = fetchPool(db, uuid, 't', T0).items[0];
  assert.equal(item.invalid, true);
  assert.equal(item.invalid_at, T0 + 2000);
  assert.equal(item.invalid_by, 'kiro2api:dev-b');
  // 库里存的是哈希，不是明文令牌
  const row = db.prepare('SELECT invalid_hash FROM pool_items WHERE pool_uuid = ?').get(uuid);
  assert.equal(row.invalid_hash, sha256Hex('AT-1'));
  assert.notEqual(row.invalid_hash, 'AT-1');

  // 幂等：同一条再报 already，版本不再涨
  const again = markItemsInvalid(db, uuid, [{ key: 'alice@example.com', access_token: 'AT-1' }], 'dev-c', T0 + 3000);
  assert.equal(again.marked, 0);
  assert.equal(again.results[0].result, 'already');
  assert.equal(again.version, 1);

  // 重传同一条坏令牌不能洗白标记
  addItems(db, uuid, [socialItem()], 'master', T0 + 4000);
  assert.equal(fetchPool(db, uuid, 't', T0).items[0].invalid, true);
  assert.equal(fetchPool(db, uuid, 't', T0).items[0].invalid_by, 'kiro2api:dev-b');

  // 换一条不一样的令牌上传 → 覆盖并清掉标记
  addItems(db, uuid, [renewedSocial('AT-2')], 'master', T0 + 5000);
  const healed = fetchPool(db, uuid, 't', T0).items[0];
  assert.equal(healed.access_token, 'AT-2');
  assert.equal(healed.invalid, false);
  assert.equal(healed.invalid_at, null);
  assert.equal(healed.invalid_by, null);

  // 入参校验
  assert.equal(markItemsInvalid(db, uuid, 'x', 't', T0).kind, 'bad_item');
  assert.equal(markItemsInvalid(db, uuid, [{ key: 'k' }], 't', T0).kind, 'bad_item');
  assert.equal(markItemsInvalid(db, uuid, [], 't', T0).kind, 'empty');
  const nf = markItemsInvalid(db, uuid, [{ key: 'nobody', access_token: 'AT-2' }], 't', T0);
  assert.equal(nf.results[0].result, 'not_found');
  assert.equal(
    markItemsInvalid(db, '00000000-0000-0000-0000-000000000000', [{ key: 'k', access_token: 'x' }], 't', T0).kind,
    'gone'
  );
});

test('contributeItems: 从设备可新增账号或覆盖不可用条目；冲突整批拒绝', () => {
  const db = freshDb();
  const { uuid } = createPool(db, [socialItem(), idcItem()], 'tester', T0);
  markItemsInvalid(db, uuid, [{ key: 'alice@example.com', access_token: 'AT-1' }], 'dev-b', T0 + 1000);

  // 新 key → 允许插入
  const added = contributeItems(
    db,
    uuid,
    [{ ...renewedSocial('AT-9'), key: 'new@example.com' }],
    'dev-b',
    T0 + 2000
  );
  assert.equal(added.kind, 'ok');
  assert.equal(added.count, 1);
  assert.equal(added.version, 2);
  assert.equal(fetchPool(db, uuid, 't', T0).items.find((i) => i.key === 'new@example.com').access_token, 'AT-9');

  // 已存在的有效条目（idc）/ 同一条坏令牌 → conflict
  assert.deepEqual(
    contributeItems(db, uuid, [idcItem()], 'dev-b', T0 + 2500).keys,
    ['bob@corp.example']
  );
  assert.deepEqual(
    contributeItems(db, uuid, [socialItem()], 'dev-b', T0 + 2500).keys,
    ['alice@example.com']
  );

  // 混合批次（新 key + 冲突 key）→ 整批拒绝，新 key 也不写入
  const mixed = contributeItems(
    db,
    uuid,
    [{ ...renewedSocial('AT-8'), key: 'mix@example.com' }, idcItem()],
    'dev-b',
    T0 + 2600
  );
  assert.equal(mixed.kind, 'conflict');
  assert.deepEqual(mixed.keys, ['bob@corp.example']);
  assert.equal(fetchPool(db, uuid, 't', T0).items.find((i) => i.key === 'mix@example.com'), undefined);

  // 不同令牌覆盖坏条目 → 成功并清标记
  const ok = contributeItems(db, uuid, [renewedSocial('AT-2')], 'dev-b', T0 + 3000);
  assert.equal(ok.kind, 'ok');
  assert.equal(ok.version, 3);
  const healed = fetchPool(db, uuid, 't', T0).items.find((i) => i.key === 'alice@example.com');
  assert.equal(healed.access_token, 'AT-2');
  assert.equal(healed.invalid, false);
  // 已恢复的条目再让从设备改 → conflict
  assert.equal(
    contributeItems(db, uuid, [renewedSocial('AT-3')], 'dev-b', T0 + 4000).kind,
    'conflict'
  );
});

test('HTTP: 从设备新增 / 覆盖 / 冲突；待审批与已移除设备 401', async () => {
  const env = freshEnv();
  const created = await call(env, 'POST', '/v1/pool', {
    deviceId: 'master-1',
    deviceName: '主 Mac',
    items: [socialItem()],
  });
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };
  const devB = { 'x-pool-device': 'dev-b' };
  const devC = { 'x-pool-device': 'dev-c' };
  await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'dev-b', deviceName: '书房 Mac' });
  await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'dev-c', deviceName: '办公室 PC' });
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/approve`, {}, master);

  const newItem = { ...renewedSocial('AT-9'), key: 'new@example.com' };
  // 待审批设备 → 401 pending_approval
  const pending = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [newItem] }, devC);
  assert.equal(pending.status, 401);
  assert.equal(pending.body.error, 'pending_approval');
  // 已批准设备新增 → 200，主设备 ping 能看到
  const added = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [newItem] }, devB);
  assert.equal(added.status, 200);
  const masterPing = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, master);
  assert.deepEqual(masterPing.body.items.map((i) => i.key), ['alice@example.com', 'new@example.com']);
  // 覆盖主设备手上的有效条目 → 409，池内容不变
  const conflict = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [renewedSocial('AT-X')] }, devB);
  assert.equal(conflict.status, 409);
  assert.equal(conflict.body.error, 'item_conflict');
  assert.deepEqual(conflict.body.keys, ['alice@example.com']);
  assert.equal(
    fetchPool(env.DB, uuid, 't', T0).items.find((i) => i.key === 'alice@example.com').access_token,
    'AT-1'
  );
  // 已移除设备 → 401 device_removed
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/remove`, {}, master);
  const removed = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [newItem] }, devB);
  assert.equal(removed.status, 401);
  assert.equal(removed.body.error, 'device_removed');
});

test('HTTP: 任一设备上报 401 标不可用，从设备可用不同令牌覆盖；pending / removed 不可上报', async () => {
  const env = freshEnv();
  const created = await call(env, 'POST', '/v1/pool', {
    deviceId: 'master-1',
    deviceName: '主 Mac',
    items: [socialItem()],
  });
  assert.equal(created.status, 201);
  const uuid = created.body.uuid;
  const master = { 'x-pool-master': created.body.masterToken };
  const devB = { 'x-pool-device': 'dev-b' };
  const devC = { 'x-pool-device': 'dev-c' };

  await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'dev-b', deviceName: '书房 Mac' });
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/approve`, {}, master);
  await call(env, 'POST', `/v1/pool/${uuid}/join`, { deviceId: 'dev-c', deviceName: '办公室 PC' });

  // 没凭据 → 401
  const anon = await call(env, 'POST', `/v1/pool/${uuid}/items/invalid`, {
    items: [{ key: 'alice@example.com', access_token: 'AT-1' }],
  });
  assert.equal(anon.status, 401);
  // 等待审批的从设备 → 401 pending_approval
  const pending = await call(env, 'POST', `/v1/pool/${uuid}/items/invalid`, {
    items: [{ key: 'alice@example.com', access_token: 'AT-1' }],
  }, devC);
  assert.equal(pending.status, 401);
  assert.equal(pending.body.error, 'pending_approval');

  // 已同意从设备上报 → marked
  const reported = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items/invalid`,
    { items: [{ key: 'alice@example.com', access_token: 'AT-1' }], actor: 'kiro2api:dev-b' },
    devB
  );
  assert.equal(reported.status, 200);
  assert.equal(reported.body.marked, 1);
  assert.equal(reported.body.results[0].result, 'marked');

  // ping 与 GET 都带 invalid 标记
  const ping = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, devB);
  assert.equal(ping.status, 200);
  assert.equal(ping.body.items[0].invalid, true);
  assert.equal(typeof ping.body.items[0].invalid_at, 'number');
  assert.equal(ping.body.items[0].invalid_by, 'kiro2api:dev-b');
  const got = await call(env, 'GET', `/v1/pool/${uuid}`, undefined, master);
  assert.equal(got.body.items[0].invalid, true);

  // 从设备重传同一条坏令牌 → 409 item_conflict，标记还在
  const same = await call(env, 'POST', `/v1/pool/${uuid}/items`, { items: [socialItem()] }, devB);
  assert.equal(same.status, 409);
  assert.equal(same.body.error, 'item_conflict');
  // 从设备新增账号 → 200，主从 ping 都能看到
  const addNew = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items`,
    { items: [{ ...renewedSocial('AT-9'), key: 'new@example.com' }] },
    devB
  );
  assert.equal(addNew.status, 200);
  const afterAdd = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, devB);
  assert.deepEqual(
    afterAdd.body.items.map((i) => i.key),
    ['alice@example.com', 'new@example.com']
  );

  // 从设备用不同令牌覆盖 → 200，标记被清掉
  const overwrite = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items`,
    { items: [renewedSocial('AT-2')] },
    devB
  );
  assert.equal(overwrite.status, 200);
  const ping2 = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, devB);
  assert.equal(ping2.body.items[0].access_token, 'AT-2');
  assert.equal(ping2.body.items[0].invalid, false);

  // 主设备也可以用新令牌覆盖 / 直接上传
  const masterReport = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items/invalid`,
    { items: [{ key: 'alice@example.com', access_token: 'AT-2' }] },
    master
  );
  assert.equal(masterReport.status, 200);
  assert.equal(masterReport.body.marked, 1);
  const masterHeal = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items`,
    { items: [renewedSocial('AT-3', 'RT-3')] },
    master
  );
  assert.equal(masterHeal.status, 200);
  const ping3 = await call(env, 'POST', `/v1/pool/${uuid}/ping`, {}, master);
  assert.equal(ping3.body.items[0].access_token, 'AT-3');
  assert.equal(ping3.body.items[0].invalid, false);

  // 被移除的从设备上报 → 401 device_removed
  await call(env, 'POST', `/v1/pool/${uuid}/devices/dev-b/remove`, {}, master);
  const removed = await call(
    env,
    'POST',
    `/v1/pool/${uuid}/items/invalid`,
    { items: [{ key: 'alice@example.com', access_token: 'AT-3' }] },
    devB
  );
  assert.equal(removed.status, 401);
  assert.equal(removed.body.error, 'device_removed');

  // 入参校验 / 方法不对
  const bad = await call(env, 'POST', `/v1/pool/${uuid}/items/invalid`, { items: 'x' }, master);
  assert.equal(bad.status, 400);
  assert.equal(bad.body.error, 'bad_item');
  assert.equal(
    (await call(env, 'GET', `/v1/pool/${uuid}/items/invalid`, undefined, master)).status,
    405
  );
});
