// 表结构（唯一真源）：启动时幂等执行；测试用例直接用 `:memory:` 跑同一份。
//
// 云池是「云端续签」：服务端存整池凭据并负责把快过期的令牌换新，客户端只做上传 / 绑定 / ping。
// 落库用 Node 24 内置的 node:sqlite —— 单容器、单文件、挂个卷就能跑，不需要外部 MySQL。
//
// 权限模型（主设备 / 从设备）：
//   pools.master_hash    主设备令牌的 SHA-256（主设备在创建池时拿到明文，服务端不存明文）
//   pool_devices         从设备登记表：pending（待主设备同意）/ approved / removed
// 条目按行存：一行一个账号（payload 是规范化后的整条 JSON）。
export const SCHEMA_SQL = `
CREATE TABLE IF NOT EXISTS pools (
  uuid          TEXT PRIMARY KEY,
  master_hash   TEXT NOT NULL DEFAULT '',
  master_device TEXT,
  master_name   TEXT NOT NULL DEFAULT '',
  version       INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL DEFAULT 0,
  updated_at    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS pool_items (
  pool_uuid    TEXT    NOT NULL,
  item_key     TEXT    NOT NULL,
  payload      TEXT    NOT NULL,
  updated_at   INTEGER,
  -- 令牌不可用标记：哪条 access_token 被客户端用出 401（只存哈希），以及谁/何时标的
  invalid_hash TEXT    NOT NULL DEFAULT '',
  invalid_at   INTEGER,
  invalid_by   TEXT,
  PRIMARY KEY (pool_uuid, item_key)
);

CREATE TABLE IF NOT EXISTS pool_devices (
  pool_uuid    TEXT    NOT NULL,
  device_id    TEXT    NOT NULL,
  name         TEXT    NOT NULL DEFAULT '',
  remark       TEXT    NOT NULL DEFAULT '',
  status       TEXT    NOT NULL DEFAULT 'pending',
  created_at   INTEGER NOT NULL DEFAULT 0,
  approved_at  INTEGER,
  removed_at   INTEGER,
  last_seen_at INTEGER,
  PRIMARY KEY (pool_uuid, device_id)
);

CREATE TABLE IF NOT EXISTS pool_events (
  id    INTEGER PRIMARY KEY AUTOINCREMENT,
  uuid  TEXT    NOT NULL,
  at    INTEGER NOT NULL,
  kind  TEXT    NOT NULL,
  actor TEXT,
  note  TEXT
);

CREATE INDEX IF NOT EXISTS idx_pool_events_uuid_at ON pool_events (uuid, at);
`;

/** 旧库补列：CREATE TABLE IF NOT EXISTS 不会给已存在的表加新列 */
function ensureColumns(db, table, columns) {
  const cols = new Set(db.prepare(`PRAGMA table_info(${table})`).all().map((row) => row.name));
  for (const [name, ddl] of columns) {
    if (!cols.has(name)) db.exec(`ALTER TABLE ${table} ADD COLUMN ${ddl}`);
  }
}

const EXTRA_COLUMNS = {
  pools: [
    ['master_hash', "master_hash TEXT NOT NULL DEFAULT ''"],
    ['master_device', 'master_device TEXT'],
    ['master_name', "master_name TEXT NOT NULL DEFAULT ''"],
  ],
  pool_devices: [['remark', "remark TEXT NOT NULL DEFAULT ''"]],
  pool_items: [
    ['invalid_hash', "invalid_hash TEXT NOT NULL DEFAULT ''"],
    ['invalid_at', 'invalid_at INTEGER'],
    ['invalid_by', 'invalid_by TEXT'],
  ],
};

/** 建表（幂等）。表结构永远由代码带起来，不需要单独执行迁移脚本。 */
export function ensureSchema(db) {
  db.exec(SCHEMA_SQL);
  for (const [table, columns] of Object.entries(EXTRA_COLUMNS)) {
    ensureColumns(db, table, columns);
  }
}
