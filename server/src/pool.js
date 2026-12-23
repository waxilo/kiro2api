/**
 * kiro2api 云池服务 —— 跨机器共用同一批 Kiro 账号：服务端只做存储与分发。
 *
 * ## 主设备 / 从设备
 *
 *   - **主设备**：上传账号列表创建池（`POST /v1/pool`），服务端返回池 `uuid` 与
 *     `masterToken`（明文只出现这一次，库里只存 SHA-256）。主设备凭 `x-pool-master`
 *     管理云端账号增删与从设备；其它设备拿到了 `uuid` 但没被批准，ping 一律 401。
 *   - **从设备**：用 `uuid` 申请绑定（`POST /v1/pool/:uuid/join`），先进入 `pending`，
 *     等主设备在管理接口 / 桌面端「云端管理」里同意后变 `approved`，之后凭
 *     `x-pool-device: <deviceId>` 正常 ping 拿最新 token 列表。
 *   - **移除**：主设备移除从设备后其状态变 `removed`，该设备之后 ping 返回
 *     `401 {"error":"device_removed"}`，也拿不到整池 token。
 *
 * ## 接口
 *
 *   POST   /v1/pool                             上传账号列表，颁发 uuid + masterToken（主设备）
 *   POST   /v1/pool/:uuid/join                  从设备申请绑定（pending / approved / removed）
 *   POST   /v1/pool/:uuid/ping                  主设备或已批准从设备 ping：pong 回最新 token 列表（只读，不续签）
 *   GET    /v1/pool/:uuid                       只读取件（主设备或已批准从设备）
 *   DELETE /v1/pool/:uuid                       删池（仅主设备）
 *   GET    /v1/pool/:uuid/devices               从设备列表（仅主设备）
 *   POST   /v1/pool/:uuid/devices/:id/approve   同意 / 恢复一个从设备（仅主设备）
 *   POST   /v1/pool/:uuid/devices/:id/remove    移除从设备（仅主设备；被移除设备之后 ping 401）
 *   POST   /v1/pool/:uuid/devices/:id/remark    给从设备写备注（仅主设备；pong 里会带给从设备）
 *   POST   /v1/pool/:uuid/items                 添加 / 更新云端账号（主设备；从设备仅可覆盖「已标不可用且令牌不同」的条目）
 *   POST   /v1/pool/:uuid/items/invalid         任一设备上报「某条令牌用出 401」，把它标记为不可用
 *   POST   /v1/pool/:uuid/items/remove          删除云端账号（仅主设备）
 *
 * ## 续签放在主设备侧，服务端不碰上游
 *
 * Kiro 的 refreshToken 是单链轮换：每刷一次就换新，上游只认最新那一条。多台机器各自续签
 * 会把彼此的链顶死，所以续签只有一台机器做 —— **主设备**：桌面端（保活 / 代理 / 手动刷新）
 * 续签完成后把新令牌 upsert 回 `POST /v1/pool/:uuid/items`，从设备只 ping 服务端取最新列表，
 * 自身不续签、不上传。服务端不持有任何上游续签逻辑，ping 是纯读取。
 *
 * ## 原子性靠单条 SQL
 *
 * 建池、改条目都在 SQLite 同步事务（BEGIN IMMEDIATE）里完成。
 */

import { createHash, randomBytes, randomUUID, timingSafeEqual } from 'node:crypto';

/** 一池最多塞多少条账号 */
export const MAX_ITEMS = 200;
/** 条目 key 长度上限（客户端 key 是邮箱 / profileArn / 本地 id，远小于它） */
export const MAX_KEY_LEN = 200;
/** 单条规范化后 payload 的字节上限：token + IdC registration 一起，防呆 */
export const MAX_ITEM_BYTES = 256 * 1024;
/** 设备标识与设备名长度上限 */
export const MAX_DEVICE_ID_LEN = 128;
export const MAX_DEVICE_NAME_LEN = 80;
/** 设备备注长度上限（主设备给从设备打的标签，例如「张三的 MacBook」） */
export const MAX_REMARK_LEN = 120;
/** uuid 形态校验：只挡明显不是 uuid 的路径 */
export const UUID_RE =
  /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;
/** 设备标识只允许这些字符：会进 URL 路径与请求头 */
const DEVICE_ID_RE = /^[A-Za-z0-9._:-]+$/;

// ── 小工具 ────────────────────────────────────────────────────────────────

export function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { 'content-type': 'application/json; charset=utf-8' },
  });
}

/** 取干净字符串（空串与纯空白归零） */
function str(v) {
  return typeof v === 'string' ? v.trim() : '';
}

/** 取毫秒时间戳；非有限数一律 null（不写 0：0 会被读成 1970 年） */
function ms(v) {
  const n = Number(v);
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : null;
}

/** Kiro 令牌里的 expiresAt 是 RFC3339 字符串，条目里同时接受毫秒数 */
export function parseMs(v) {
  if (typeof v === 'number') return ms(v);
  if (typeof v !== 'string' || !v.trim()) return null;
  const t = Date.parse(v);
  return Number.isFinite(t) && t > 0 ? Math.trunc(t) : null;
}

function changes(res) {
  return Number(res?.changes ?? 0);
}

async function readJson(request) {
  try {
    const body = await request.json();
    return body && typeof body === 'object' && !Array.isArray(body) ? body : null;
  } catch {
    return null;
  }
}

function header(request, name) {
  return str(request.headers.get(name) || '');
}

/** 谁在操作：机器标识只进审计，不参与任何判断 */
function actorOf(request, body) {
  const h = request.headers.get('x-pool-actor') || request.headers.get('x-cred-actor');
  return str(h) || str(body?.actor) || 'unknown';
}

export function sha256Hex(value) {
  return createHash('sha256').update(String(value)).digest('hex');
}

function tokenMatches(storedHash, token) {
  if (!storedHash || !token) return false;
  const a = Buffer.from(sha256Hex(token), 'hex');
  const b = Buffer.from(storedHash, 'hex');
  return a.length === b.length && timingSafeEqual(a, b);
}

/** 设备标识规范化：空 / 超长 / 非法字符一律返回空串（调用方据此报 bad_device） */
export function normalizeDeviceId(v) {
  const s = str(v);
  if (!s || s.length > MAX_DEVICE_ID_LEN || !DEVICE_ID_RE.test(s)) return '';
  return s;
}

export function normalizeDeviceName(v) {
  const s = str(v);
  return s ? s.slice(0, MAX_DEVICE_NAME_LEN) : '未命名设备';
}

/** 设备备注：去控制字符、折叠连续空白、截断到上限；空串表示清空备注 */
export function normalizeRemark(v) {
  const s = str(v).replace(/[\u0000-\u001f\u007f]+/g, ' ').replace(/\s+/g, ' ').trim();
  return s.slice(0, MAX_REMARK_LEN);
}

// ── 条目规范化 ────────────────────────────────────────────────────────────

/**
 * 规范化一条 Kiro 账号凭证。
 *
 * 入参接受两种形态：
 *   - **完整形态**（桌面端上传的）：`{ key, label?, email?, token: {...}, registration?: {...} }`
 *     —— `token` 就是磁盘上的 `kiro-auth-token.json`，`registration` 是 IdC 的客户端注册文件
 *     （`clientId` / `clientSecret` / `expiresAt`，云端续签 IdC 账号必须有它）；
 *   - **扁平形态**（curl 手测友好的）：`{ key, access_token, refresh_token, email?, region?,
 *     auth_method?, provider?, profile_arn?, expires_at?, token?, registration? }`。
 *
 * 输出固定字段（两条路径归一）：
 *   key / label / email / region / auth_method / provider / profile_arn /
 *   access_token / refresh_token / expires_at(ms|null) / rt_expires_at(ms|null) /
 *   updated_at(ms|null) / token(object) / registration(object|null)。
 *
 * 两个 token 都为空的条目直接丢弃（没有凭证的条目搬过去毫无意义）。
 * key 缺失时按 email（小写）→ profileArn 兜底；都没有则丢弃。
 */
export function normalizeItem(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const tokenIn =
    raw.token && typeof raw.token === 'object' && !Array.isArray(raw.token) ? raw.token : null;
  const regIn =
    raw.registration && typeof raw.registration === 'object' && !Array.isArray(raw.registration)
      ? raw.registration
      : null;

  const access = str(raw.access_token) || str(tokenIn?.accessToken);
  const refresh = str(raw.refresh_token) || str(tokenIn?.refreshToken);
  if (!access && !refresh) return null;

  const email = str(raw.email) || str(tokenIn?.email);
  const profileArn = str(raw.profile_arn) || str(tokenIn?.profileArn);
  const key = str(raw.key) || email.toLowerCase() || profileArn;
  if (!key) return null;

  const region = str(raw.region) || str(tokenIn?.region);
  const authMethod = str(raw.auth_method) || str(tokenIn?.authMethod);
  const provider = str(raw.provider) || str(tokenIn?.provider);
  const expiresAt = ms(raw.expires_at) ?? parseMs(tokenIn?.expiresAt);
  const rtExpiresAt = ms(raw.rt_expires_at) ?? parseMs(regIn?.expiresAt);

  // token 为底，去掉本机路径字段；扁平字段缺省时以 token 为准，反之补进 token
  const token = { ...(tokenIn || {}) };
  delete token.cachePath;
  if (access) token.accessToken = access;
  if (refresh) token.refreshToken = refresh;
  if (region) token.region = region;
  if (authMethod) token.authMethod = authMethod;
  if (provider) token.provider = provider;
  if (profileArn) token.profileArn = profileArn;
  if (email) token.email = email;
  if (!token.expiresAt && expiresAt) token.expiresAt = new Date(expiresAt).toISOString();

  const registration = regIn ? { ...regIn } : null;
  const label = str(raw.label) || email || provider || key;

  return {
    key,
    label,
    email,
    region,
    auth_method: authMethod,
    provider,
    profile_arn: profileArn,
    access_token: access,
    refresh_token: refresh,
    expires_at: expiresAt,
    rt_expires_at: rtExpiresAt,
    updated_at: ms(raw.updated_at),
    token,
    registration,
  };
}

/** 整池规范化：按 key 去重（后到的覆盖先到的），截断到 MAX_ITEMS */
export function normalizeItems(list) {
  if (!Array.isArray(list)) return [];
  const byKey = new Map();
  for (const raw of list) {
    const item = normalizeItem(raw);
    if (item) byKey.set(item.key, item);
  }
  return [...byKey.values()].slice(0, MAX_ITEMS);
}

/** 条目是否都在尺寸限制内（key 长度 + payload 字节数） */
export function itemsFit(items) {
  return items.every(
    (i) =>
      i.key.length <= MAX_KEY_LEN &&
      Buffer.byteLength(JSON.stringify(i), 'utf8') <= MAX_ITEM_BYTES
  );
}

/** 删除 / 移除用的 key 列表：非字符串 / 超长一律拒绝 */
export function normalizeRemove(list) {
  if (list === undefined || list === null) return [];
  if (!Array.isArray(list)) throw new TypeError('remove must be an array');
  const out = new Set();
  for (const raw of list) {
    if (typeof raw !== 'string') throw new TypeError('remove keys must be strings');
    const key = raw.trim();
    if (!key) continue;
    if (key.length > MAX_KEY_LEN) throw new RangeError(`remove key too long (max ${MAX_KEY_LEN})`);
    out.add(key);
  }
  return [...out];
}

// ── 读写 ──────────────────────────────────────────────────────────────────

function readPoolRow(db, uuid) {
  return db
    .prepare(
      'SELECT uuid, master_hash, master_device, master_name, version FROM pools WHERE uuid = ?'
    )
    .get(uuid);
}

/** 条目里实际用于访问上游的 access_token（扁平字段优先，退回 token.accessToken） */
function itemAccessToken(item) {
  return (
    str(item?.access_token) ||
    str(item?.token && typeof item.token === 'object' ? item.token.accessToken : '')
  );
}

/** access_token 的哈希（空串 = 没有 access_token） */
function itemTokenHash(item) {
  const token = itemAccessToken(item);
  return token ? sha256Hex(token) : '';
}

function itemFromRow(row) {
  let payload = {};
  try {
    payload = JSON.parse(row.payload) || {};
  } catch {
    payload = {};
  }
  const invalidHash = str(row.invalid_hash);
  // 标记只对当时那条令牌有效：payload 的 access_token 与标记哈希对不上就不算不可用
  const currentHash = itemTokenHash(payload);
  const invalid = invalidHash !== '' && currentHash !== '' && currentHash === invalidHash;
  return {
    ...payload,
    key: row.item_key,
    updated_at: payload.updated_at ?? (row.updated_at === null ? null : Number(row.updated_at)),
    invalid,
    invalid_at: invalid ? ms(row.invalid_at) : null,
    invalid_by: invalid ? str(row.invalid_by) || null : null,
  };
}

function readPoolItems(db, uuid) {
  const rows = db
    .prepare(
      'SELECT item_key, payload, updated_at, invalid_hash, invalid_at, invalid_by ' +
        'FROM pool_items WHERE pool_uuid = ? ORDER BY item_key'
    )
    .all(uuid);
  return rows.map(itemFromRow);
}

function insertItems(db, uuid, items) {
  if (!items.length) return;
  const select = db.prepare(
    'SELECT invalid_hash, invalid_at, invalid_by FROM pool_items WHERE pool_uuid = ? AND item_key = ?'
  );
  const stmt = db.prepare(
    'INSERT INTO pool_items (pool_uuid, item_key, payload, updated_at, invalid_hash, invalid_at, invalid_by) ' +
      'VALUES (?, ?, ?, ?, ?, ?, ?) ' +
      'ON CONFLICT(pool_uuid, item_key) DO UPDATE SET payload = excluded.payload, updated_at = excluded.updated_at, ' +
      'invalid_hash = excluded.invalid_hash, invalid_at = excluded.invalid_at, invalid_by = excluded.invalid_by'
  );
  for (const it of items) {
    const existing = select.get(uuid, it.key);
    let invalidHash = '';
    let invalidAt = null;
    let invalidBy = null;
    if (existing && existing.invalid_hash) {
      const hash = itemTokenHash(it);
      // 上传的令牌和「被标不可用」的那条不一样 → 允许覆盖并清掉标记；
      // 一样（客户端手里还是那条坏令牌）→ 保留标记，不能靠重传把自己洗白。
      if (!hash || hash === existing.invalid_hash) {
        invalidHash = existing.invalid_hash;
        invalidAt = existing.invalid_at ?? null;
        invalidBy = existing.invalid_by ?? null;
      }
    }
    stmt.run(uuid, it.key, JSON.stringify(it), it.updated_at ?? null, invalidHash, invalidAt, invalidBy);
  }
}

function deviceFromRow(row) {
  if (!row) return null;
  return {
    deviceId: row.device_id,
    name: row.name || '未命名设备',
    remark: row.remark || '',
    status: row.status,
    createdAt: ms(row.created_at),
    approvedAt: ms(row.approved_at),
    removedAt: ms(row.removed_at),
    lastSeenAt: ms(row.last_seen_at),
  };
}

function readDeviceRow(db, uuid, deviceId) {
  return db
    .prepare('SELECT * FROM pool_devices WHERE pool_uuid = ? AND device_id = ?')
    .get(uuid, deviceId);
}

/** 主设备的公开身份（设备名 + 设备标识），pong / 401 / join 响应里都带给从设备 */
function poolMaster(pool) {
  return { deviceId: pool.master_device || null, name: pool.master_name || '主设备' };
}

function masterIdentity(db, uuid) {
  const pool = readPoolRow(db, uuid);
  return pool ? poolMaster(pool) : null;
}

/**
 * 池内设备目录（给 ping 的 pong 用，主设备与已批准从设备都能看）：
 * 主设备排第一（role=master），后面是已同意的从设备（含备注）。
 * 待审批 / 已移除的从设备只出现在主设备的 `GET /devices` 里，不向其它设备广播。
 */
function poolDirectory(db, uuid) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return null;
  const master = poolMaster(pool);
  const rows = db
    .prepare(
      "SELECT * FROM pool_devices WHERE pool_uuid = ? AND status = 'approved' " +
        'ORDER BY approved_at ASC, created_at ASC'
    )
    .all(uuid);
  return {
    master,
    devices: [
      { ...master, remark: '', role: 'master' },
      ...rows.map((row) => ({
        deviceId: row.device_id,
        name: row.name || '未命名设备',
        remark: row.remark || '',
        role: 'device',
      })),
    ],
  };
}

/** 审计事件：纯旁路，写不进去也不让请求失败 */
function logEvent(db, uuid, kind, actor, note, at) {
  try {
    db.prepare('INSERT INTO pool_events (uuid, at, kind, actor, note) VALUES (?, ?, ?, ?, ?)').run(
      uuid,
      at,
      kind,
      actor ?? null,
      note ?? null
    );
  } catch {
    /* 审计失败不影响主流程 */
  }
}

function withTransaction(db, fn) {
  db.exec('BEGIN IMMEDIATE');
  try {
    const result = fn();
    db.exec('COMMIT');
    return result;
  } catch (err) {
    try {
      db.exec('ROLLBACK');
    } catch {
      /* ignore */
    }
    throw err;
  }
}

// ── 鉴权 ──────────────────────────────────────────────────────────────────

/**
 * 判断请求属于谁：
 *   - `{ kind:'main' }`    主设备（x-pool-master 匹配池的 master_hash）
 *   - `{ kind:'device' }`  已批准的从设备（x-pool-device 对应 approved 记录）
 *   - `{ kind:'denied' }`  401：pending / removed / 未登记 / 没带凭据
 *   - `{ kind:'gone' }`    池不存在
 */
export function resolveAccess(db, uuid, masterToken, deviceId) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };
  if (tokenMatches(pool.master_hash, str(masterToken))) {
    return { kind: 'master', pool, deviceId: str(pool.master_device) || null };
  }
  const id = str(deviceId);
  if (!id) return { kind: 'denied', error: 'unauthorized' };
  const row = readDeviceRow(db, uuid, id);
  if (!row) return { kind: 'denied', error: 'device_not_registered' };
  if (row.status === 'pending') return { kind: 'denied', error: 'pending_approval' };
  if (row.status === 'removed') return { kind: 'denied', error: 'device_removed' };
  if (row.status !== 'approved') return { kind: 'denied', error: 'unauthorized' };
  return { kind: 'device', pool, deviceId: id };
}

/** 主设备鉴权（管理接口与删池用）：返回池行或 null（不存在或令牌不对） */
export function verifyMaster(db, uuid, masterToken) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return null;
  return tokenMatches(pool.master_hash, str(masterToken)) ? pool : null;
}

// ── 业务 ──────────────────────────────────────────────────────────────────

/** 新建一池：uuid 与主设备令牌都由服务端颁发，版本从 0 开始 */
export function createPool(db, rawItems, actor, at, opts = {}) {
  const items = normalizeItems(rawItems);
  const uuid = randomUUID();
  const masterToken = randomBytes(32).toString('hex');
  const masterDevice = normalizeDeviceId(opts.deviceId) || null;
  const masterName = normalizeDeviceName(opts.deviceName);
  withTransaction(db, () => {
    db.prepare(
      'INSERT INTO pools (uuid, master_hash, master_device, master_name, version, created_at, updated_at) ' +
        'VALUES (?, ?, ?, ?, 0, ?, ?)'
    ).run(uuid, sha256Hex(masterToken), masterDevice, masterName, at, at);
    insertItems(db, uuid, items);
  });
  logEvent(db, uuid, 'created', actor, `${items.length} 项`, at);
  return { uuid, masterToken, version: 0, count: items.length };
}

/** 只读取件：不触发续签 */
export function fetchPool(db, uuid, actor, at) {
  const row = readPoolRow(db, uuid);
  if (!row) return { kind: 'gone' };
  const items = readPoolItems(db, uuid);
  logEvent(db, uuid, 'fetched', actor, null, at);
  return { kind: 'ok', items, version: Number(row.version) };
}

/**
 * ping：返回整池当前令牌（只读，不续签、不碰上游）。
 *
 * 鉴权由路由层（resolveAccess）完成；`opts.deviceId` 存在时顺手更新该从设备的 `last_seen_at`。
 * 续签由主设备在本地完成后通过 `POST /v1/pool/:uuid/items` 上传，从设备下一轮 ping 自然拿到。
 *
 * 返回 `{ kind:'ok', items, version }` 或 `{ kind:'gone' }`。
 */
export function pingPool(db, uuid, actor, at, opts = {}) {
  const row = readPoolRow(db, uuid);
  if (!row) return { kind: 'gone' };

  if (opts.deviceId) {
    try {
      db.prepare(
        'UPDATE pool_devices SET last_seen_at = ? WHERE pool_uuid = ? AND device_id = ? AND status = ?'
      ).run(at, uuid, opts.deviceId, 'approved');
    } catch {
      /* 心跳写不进去不影响 ping */
    }
  }

  logEvent(db, uuid, 'ping', actor, null, at);
  return { kind: 'ok', items: readPoolItems(db, uuid), version: Number(row.version) };
}

/**
 * 从设备申请绑定：
 *   - 新设备 → 写 pending 记录，等主设备同意；
 *   - 已批准 → 幂等返回 approved（刷新设备名）；
 *   - 已移除 → 返回 removed（主设备需先在管理页重新同意才可恢复）；
 *   - 已 pending → 返回 pending。
 */
export function joinPool(db, uuid, raw, actor, at) {
  const deviceId = normalizeDeviceId(raw?.deviceId);
  if (!deviceId) return { kind: 'bad_device' };
  const name = normalizeDeviceName(raw?.deviceName);
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };

  const existing = readDeviceRow(db, uuid, deviceId);
  if (existing) {
    if (existing.status === 'removed') {
      return { kind: 'removed', device: deviceFromRow(existing) };
    }
    db.prepare(
      'UPDATE pool_devices SET name = ? WHERE pool_uuid = ? AND device_id = ?'
    ).run(name, uuid, deviceId);
    const row = readDeviceRow(db, uuid, deviceId);
    if (existing.status === 'approved') {
      db.prepare(
        'UPDATE pool_devices SET last_seen_at = ? WHERE pool_uuid = ? AND device_id = ?'
      ).run(at, uuid, deviceId);
      return { kind: 'approved', device: deviceFromRow(readDeviceRow(db, uuid, deviceId)) };
    }
    logEvent(db, uuid, 'join_pending', actor, `${name} (${deviceId})`, at);
    return { kind: 'pending', device: deviceFromRow(row) };
  }

  db.prepare(
    'INSERT INTO pool_devices (pool_uuid, device_id, name, status, created_at) VALUES (?, ?, ?, ?, ?)'
  ).run(uuid, deviceId, name, 'pending', at);
  logEvent(db, uuid, 'join_requested', actor, `${name} (${deviceId})`, at);
  return { kind: 'pending', device: deviceFromRow(readDeviceRow(db, uuid, deviceId)) };
}

/** 管理接口：从设备列表（含主设备自身信息） */
export function listPoolDevices(db, uuid) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return null;
  const rows = db
    .prepare(
      'SELECT * FROM pool_devices WHERE pool_uuid = ? ' +
        "ORDER BY CASE status WHEN 'pending' THEN 0 WHEN 'approved' THEN 1 ELSE 2 END, created_at ASC"
    )
    .all(uuid);
  return {
    master: poolMaster(pool),
    devices: rows.map(deviceFromRow),
  };
}

/** 同意 / 恢复一个从设备 */
export function approveDevice(db, uuid, rawDeviceId, actor, at) {
  const deviceId = normalizeDeviceId(rawDeviceId);
  if (!deviceId) return { kind: 'bad_device' };
  if (!readPoolRow(db, uuid)) return { kind: 'gone' };
  const existing = readDeviceRow(db, uuid, deviceId);
  if (!existing) return { kind: 'not_found' };
  db.prepare(
    "UPDATE pool_devices SET status = 'approved', approved_at = ?, removed_at = NULL WHERE pool_uuid = ? AND device_id = ?"
  ).run(at, uuid, deviceId);
  logEvent(db, uuid, 'device_approved', actor, `${existing.name} (${deviceId})`, at);
  return { kind: 'ok', device: deviceFromRow(readDeviceRow(db, uuid, deviceId)) };
}

/** 移除从设备：之后它的 ping 会被 resolveAccess 判为 removed → 401 device_removed */
export function removeDevice(db, uuid, rawDeviceId, actor, at) {
  const deviceId = normalizeDeviceId(rawDeviceId);
  if (!deviceId) return { kind: 'bad_device' };
  if (!readPoolRow(db, uuid)) return { kind: 'gone' };
  const existing = readDeviceRow(db, uuid, deviceId);
  if (!existing) return { kind: 'not_found' };
  db.prepare(
    "UPDATE pool_devices SET status = 'removed', removed_at = ? WHERE pool_uuid = ? AND device_id = ?"
  ).run(at, uuid, deviceId);
  logEvent(db, uuid, 'device_removed', actor, `${existing.name} (${deviceId})`, at);
  return { kind: 'ok', device: deviceFromRow(readDeviceRow(db, uuid, deviceId)) };
}

/** 主设备给从设备写备注（空串 = 清空）。设备名由从设备自报，备注由主设备维护。 */
export function setDeviceRemark(db, uuid, rawDeviceId, rawRemark, actor, at) {
  const deviceId = normalizeDeviceId(rawDeviceId);
  if (!deviceId) return { kind: 'bad_device' };
  if (!readPoolRow(db, uuid)) return { kind: 'gone' };
  const existing = readDeviceRow(db, uuid, deviceId);
  if (!existing) return { kind: 'not_found' };
  const remark = normalizeRemark(rawRemark);
  db.prepare('UPDATE pool_devices SET remark = ? WHERE pool_uuid = ? AND device_id = ?').run(
    remark,
    uuid,
    deviceId
  );
  logEvent(db, uuid, 'device_remark', actor, `${existing.name} (${deviceId}): ${remark}`, at);
  return { kind: 'ok', device: deviceFromRow(readDeviceRow(db, uuid, deviceId)) };
}

/** 「令牌不可用」上报的入参校验：每条必须带 key 与 access_token */
function normalizeInvalidReports(list) {
  if (!Array.isArray(list)) throw new TypeError('invalid reports must be an array');
  const out = [];
  for (const raw of list) {
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
      throw new TypeError('invalid report must be an object');
    }
    const key = str(raw.key);
    const token = str(raw.access_token) || str(typeof raw.token === 'string' ? raw.token : '');
    if (!key || key.length > MAX_KEY_LEN || !token) {
      throw new RangeError('invalid report requires key and access_token');
    }
    out.push({ key, token });
  }
  return out;
}

/**
 * 上报某条云端令牌用出 401：把它标记为不可用（只存令牌哈希）。
 *
 * * 只有当上报的令牌和云端当前存的那条一致才标记 —— 如果主设备已经续签上传了新令牌，
 *   这份针对旧令牌的 401 属于过期报告（`stale`），绝不把新令牌标坏。
 * * 幂等：同一条已被标记过返回 `already`，不重复 bump 版本。
 * * 标记只针对这一条令牌；后续有客户端上传一个**不一样**的令牌就会清掉标记（见 insertItems）。
 */
export function markItemsInvalid(db, uuid, rawItems, actor, at) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };
  let reports;
  try {
    reports = normalizeInvalidReports(rawItems);
  } catch {
    return { kind: 'bad_item' };
  }
  if (!reports.length) return { kind: 'empty' };
  let version = Number(pool.version);
  let marked = 0;
  const results = [];
  withTransaction(db, () => {
    const select = db.prepare(
      'SELECT payload, invalid_hash FROM pool_items WHERE pool_uuid = ? AND item_key = ?'
    );
    const update = db.prepare(
      'UPDATE pool_items SET invalid_hash = ?, invalid_at = ?, invalid_by = ? WHERE pool_uuid = ? AND item_key = ?'
    );
    for (const report of reports) {
      const row = select.get(uuid, report.key);
      if (!row) {
        results.push({ key: report.key, result: 'not_found' });
        continue;
      }
      let payload = {};
      try {
        payload = JSON.parse(row.payload) || {};
      } catch {
        payload = {};
      }
      const currentHash = itemTokenHash(payload);
      const reportHash = sha256Hex(report.token);
      if (!currentHash || currentHash !== reportHash) {
        results.push({ key: report.key, result: 'stale' });
        continue;
      }
      if (row.invalid_hash === reportHash) {
        results.push({ key: report.key, result: 'already' });
        continue;
      }
      update.run(reportHash, at, actor ?? null, uuid, report.key);
      marked += 1;
      results.push({ key: report.key, result: 'marked' });
    }
    if (marked > 0) {
      version += 1;
      db.prepare('UPDATE pools SET version = ?, updated_at = ? WHERE uuid = ?').run(version, at, uuid);
    }
  });
  if (marked > 0) logEvent(db, uuid, 'items_invalid', actor, `${marked} 项`, at);
  return { kind: 'ok', version, marked, results };
}

/**
 * 已同意从设备提交条目：允许**新增**账号，或覆盖「已标不可用且令牌不同」的条目。
 *
 * 已存在且仍有效的条目一律拒绝（整批 `conflict`，返回冲突的 key 列表）——
 * 主设备手上的有效令牌不能被从设备顶掉。账号删除仍归主设备。
 */
export function contributeItems(db, uuid, rawItems, actor, at) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };
  const items = normalizeItems(rawItems);
  if (!items.length) return { kind: 'empty' };
  const select = db.prepare('SELECT invalid_hash FROM pool_items WHERE pool_uuid = ? AND item_key = ?');
  const conflicts = [];
  for (const item of items) {
    const row = select.get(uuid, item.key);
    if (!row) continue; // 新 key：允许插入
    const hash = itemTokenHash(item);
    const healable = Boolean(row.invalid_hash) && Boolean(hash) && hash !== row.invalid_hash;
    if (!healable) conflicts.push(item.key);
  }
  if (conflicts.length) return { kind: 'conflict', keys: conflicts };

  let version = Number(pool.version);
  withTransaction(db, () => {
    insertItems(db, uuid, items);
    version += 1;
    db.prepare('UPDATE pools SET version = ?, updated_at = ? WHERE uuid = ?').run(version, at, uuid);
  });
  logEvent(db, uuid, 'items_contributed', actor, `${items.length} 项`, at);
  return { kind: 'ok', version, count: items.length };
}

/** 主设备添加 / 更新云端账号（upsert），版本 +1 */
export function addItems(db, uuid, rawItems, actor, at) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };
  const items = normalizeItems(rawItems);
  if (!items.length) return { kind: 'empty' };
  let version = Number(pool.version);
  withTransaction(db, () => {
    insertItems(db, uuid, items);
    version += 1;
    db.prepare('UPDATE pools SET version = ?, updated_at = ? WHERE uuid = ?').run(version, at, uuid);
  });
  logEvent(db, uuid, 'items_added', actor, `${items.length} 项`, at);
  return { kind: 'ok', version, count: items.length };
}

/** 主设备删除云端账号（按 key），版本 +1 */
export function removeItems(db, uuid, keys, actor, at) {
  const pool = readPoolRow(db, uuid);
  if (!pool) return { kind: 'gone' };
  let version = Number(pool.version);
  let removed = 0;
  withTransaction(db, () => {
    const del = db.prepare('DELETE FROM pool_items WHERE pool_uuid = ? AND item_key = ?');
    for (const key of keys) removed += changes(del.run(uuid, key));
    if (removed > 0) {
      version += 1;
      db.prepare('UPDATE pools SET version = ?, updated_at = ? WHERE uuid = ?').run(
        version,
        at,
        uuid
      );
    }
  });
  if (removed > 0) logEvent(db, uuid, 'items_removed', actor, `${removed} 项`, at);
  return { kind: 'ok', version, removed };
}

/** 删池 = 解绑：条目、设备随池一起删；绑过同一 uuid 的其它机器之后会拿到 gone */
export function deletePool(db, uuid, actor, at) {
  let removed = false;
  withTransaction(db, () => {
    const res = db.prepare('DELETE FROM pools WHERE uuid = ?').run(uuid);
    removed = changes(res) === 1;
    if (removed) {
      db.prepare('DELETE FROM pool_items WHERE pool_uuid = ?').run(uuid);
      db.prepare('DELETE FROM pool_devices WHERE pool_uuid = ?').run(uuid);
    }
  });
  if (!removed) return { kind: 'gone' };
  logEvent(db, uuid, 'deleted', actor, null, at);
  return { kind: 'ok' };
}

// ── 路由 ──────────────────────────────────────────────────────────────────

export async function handle(request, env) {
  const at = Date.now();
  const method = request.method.toUpperCase();
  const seg = new URL(request.url).pathname.split('/').filter(Boolean);
  const db = env.DB;
  const masterToken = header(request, 'x-pool-master');
  const deviceId = header(request, 'x-pool-device');

  if (seg[0] !== 'v1') return json({ error: 'not_found' }, 404);

  if (seg[1] === 'health') {
    if (method !== 'GET') return json({ error: 'method_not_allowed' }, 405);
    return json({ ok: true, now: at });
  }

  if (seg[1] !== 'pool') return json({ error: 'not_found' }, 404);

  // POST /v1/pool —— 主设备上传账号列表，服务端颁发 uuid + masterToken
  if (seg.length === 2) {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const body = await readJson(request);
    if (!body) return json({ error: 'bad_json' }, 400);
    const items = normalizeItems(body.items);
    if (!itemsFit(items)) return json({ error: 'bad_item' }, 400);
    const created = createPool(db, body.items, actorOf(request, body), at, {
      deviceId: body.deviceId,
      deviceName: body.deviceName,
    });
    return json({ ...created, now: at }, 201);
  }

  const uuid = seg[2];
  if (!UUID_RE.test(uuid)) return json({ error: 'bad_uuid' }, 400);
  const tail = seg[3] ?? '';

  // POST /v1/pool/:uuid/join —— 从设备申请绑定（无需既有凭据，uuid 就是入口）
  if (tail === 'join' && seg.length === 4) {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const body = (await readJson(request)) ?? {};
    const r = joinPool(
      db,
      uuid,
      { deviceId: body.deviceId, deviceName: body.deviceName },
      actorOf(request, body),
      at
    );
    if (r.kind === 'bad_device') return json({ error: 'bad_device' }, 400);
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (r.kind === 'removed') {
      return json({ error: 'device_removed', status: 'removed', now: at }, 401);
    }
    const statusCode = r.kind === 'pending' ? 202 : 200;
    return json(
      { status: r.kind, device: r.device, master: masterIdentity(db, uuid), uuid, now: at },
      statusCode
    );
  }

  // POST /v1/pool/:uuid/ping —— 主设备或已批准从设备 ping，pong 带最新 token 列表
  if (tail === 'ping' && seg.length === 4) {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const access = resolveAccess(db, uuid, masterToken, deviceId);
    if (access.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (access.kind === 'denied') {
      // 带上主设备身份：等待审批 / 被移除的从设备也能显示「主设备是谁」
      return json({ error: access.error, master: masterIdentity(db, uuid), now: at }, 401);
    }
    const body = (await readJson(request)) ?? {};
    const r = pingPool(db, uuid, actorOf(request, body), at, {
      deviceId: access.kind === 'device' ? access.deviceId : null,
    });
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    const directory = poolDirectory(db, uuid);
    return json({
      pong: true,
      role: access.kind,
      items: r.items,
      version: r.version,
      // 池内设备目录（主设备 + 已同意从设备，含备注）：从设备据此看到各设备名称
      master: directory.master,
      devices: directory.devices,
      now: at,
    });
  }

  // /v1/pool/:uuid —— 取件 / 删池
  if (!tail && seg.length === 3) {
    if (method === 'GET') {
      const access = resolveAccess(db, uuid, masterToken, deviceId);
      if (access.kind === 'gone') return json({ error: 'gone', now: at }, 404);
      if (access.kind === 'denied') return json({ error: access.error, now: at }, 401);
      const r = fetchPool(db, uuid, actorOf(request, null), at);
      if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
      return json({ items: r.items, version: r.version, role: access.kind, now: at });
    }

    if (method === 'DELETE') {
      const pool = verifyMaster(db, uuid, masterToken);
      if (!pool) return json({ error: 'master_required', now: at }, 401);
      const r = deletePool(db, uuid, actorOf(request, null), at);
      if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
      return json({ ok: true, now: at });
    }

    return json({ error: 'method_not_allowed' }, 405);
  }

  // POST /v1/pool/:uuid/items —— 主设备增改账号；已同意从设备仅可覆盖「已标不可用且令牌不同」的条目
  if (tail === 'items' && seg.length === 4) {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const access = resolveAccess(db, uuid, masterToken, deviceId);
    if (access.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (access.kind === 'denied') return json({ error: access.error, now: at }, 401);
    const body = await readJson(request);
    if (!body) return json({ error: 'bad_json' }, 400);
    const items = normalizeItems(body.items);
    if (!itemsFit(items)) return json({ error: 'bad_item' }, 400);
    const actor = actorOf(request, body);
    const r =
      access.kind === 'master'
        ? addItems(db, uuid, body.items, actor, at)
        : contributeItems(db, uuid, body.items, actor, at);
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (r.kind === 'empty') return json({ error: 'bad_item' }, 400);
    if (r.kind === 'conflict') {
      return json({ error: 'item_conflict', keys: r.keys, now: at }, 409);
    }
    return json({ ok: true, version: r.version, count: r.count, now: at });
  }

  // POST /v1/pool/:uuid/items/invalid —— 任一设备（主设备或已同意从设备）上报令牌 401
  if (tail === 'items' && seg.length === 5 && seg[4] === 'invalid') {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const access = resolveAccess(db, uuid, masterToken, deviceId);
    if (access.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (access.kind === 'denied') return json({ error: access.error, now: at }, 401);
    const body = await readJson(request);
    if (!body) return json({ error: 'bad_json' }, 400);
    const r = markItemsInvalid(db, uuid, body.items, actorOf(request, body), at);
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (r.kind === 'bad_item' || r.kind === 'empty') return json({ error: 'bad_item' }, 400);
    return json({ ok: true, version: r.version, marked: r.marked, results: r.results, now: at });
  }

  // 以下都是主设备管理接口：x-pool-master 必须匹配创建池时拿到的 masterToken
  const isMasterRoute =
    (tail === 'devices' && (seg.length === 4 || seg.length === 6)) ||
    (tail === 'items' && seg.length === 5 && seg[4] === 'remove');
  if (!isMasterRoute) return json({ error: 'not_found' }, 404);

  const pool = verifyMaster(db, uuid, masterToken);
  if (!pool) return json({ error: 'master_required', now: at }, 401);
  const actor = actorOf(request, null);

  // GET /v1/pool/:uuid/devices
  if (tail === 'devices' && seg.length === 4) {
    if (method !== 'GET') return json({ error: 'method_not_allowed' }, 405);
    const listed = listPoolDevices(db, uuid);
    if (!listed) return json({ error: 'gone', now: at }, 404);
    return json({ ...listed, now: at });
  }

  // POST /v1/pool/:uuid/devices/:deviceId/(approve|remove|remark)
  if (tail === 'devices' && seg.length === 6) {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    let target;
    try {
      target = decodeURIComponent(seg[4]);
    } catch {
      return json({ error: 'bad_device' }, 400);
    }
    const action = seg[5];
    if (action !== 'approve' && action !== 'remove' && action !== 'remark') {
      return json({ error: 'not_found' }, 404);
    }
    let r;
    if (action === 'remark') {
      const body = (await readJson(request)) ?? {};
      r = setDeviceRemark(db, uuid, target, body.remark, actor, at);
    } else {
      r =
        action === 'approve'
          ? approveDevice(db, uuid, target, actor, at)
          : removeDevice(db, uuid, target, actor, at);
    }
    if (r.kind === 'bad_device') return json({ error: 'bad_device' }, 400);
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    if (r.kind === 'not_found') return json({ error: 'device_not_found', now: at }, 404);
    return json({ ok: true, device: r.device, now: at });
  }

  // POST /v1/pool/:uuid/items/remove —— 主设备删除账号（按 key）
  if (tail === 'items' && seg.length === 5 && seg[4] === 'remove') {
    if (method !== 'POST') return json({ error: 'method_not_allowed' }, 405);
    const body = await readJson(request);
    if (!body) return json({ error: 'bad_json' }, 400);
    let keys;
    try {
      keys = normalizeRemove(body.keys);
    } catch {
      return json({ error: 'bad_keys' }, 400);
    }
    const r = removeItems(db, uuid, keys, actor, at);
    if (r.kind === 'gone') return json({ error: 'gone', now: at }, 404);
    return json({ ok: true, removed: r.removed, version: r.version, now: at });
  }

  return json({ error: 'not_found' }, 404);
}
