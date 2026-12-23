// SQLite 连接：Node 22.5+ / 24 内置的 node:sqlite（DatabaseSync），零第三方依赖。
//
// 单进程、单连接、全同步 —— 一个事务里不会因为 await 让别的请求插进来，
// 所以「CAS 改版本 + 标删 + upsert」天然是一个原子块（见 pool.js 的 commitPool）。
// 多实例扩容不在设计里：这是个本机 Docker 跑的私有凭证池，不是公网 SaaS。
import { DatabaseSync } from 'node:sqlite';
import { mkdirSync } from 'node:fs';
import { dirname } from 'node:path';

/** 从环境变量读库路径（默认放在 ./data/pool.sqlite；容器里由 DB_PATH=/data/pool.sqlite 指定）。 */
export function dbPathFromEnv(env) {
  const raw = String(env.DB_PATH || './data/pool.sqlite').trim();
  return raw || ':memory:';
}

export function createDatabase(path) {
  if (path !== ':memory:') {
    mkdirSync(dirname(path), { recursive: true });
  }
  const db = new DatabaseSync(path);
  db.exec('PRAGMA journal_mode = WAL');
  db.exec('PRAGMA synchronous = NORMAL');
  db.exec('PRAGMA foreign_keys = ON');
  db.exec('PRAGMA busy_timeout = 5000');
  return db;
}

/** 同步事务：BEGIN IMMEDIATE 先拿写锁，失败回滚并把原异常抛出去。 */
export function transaction(db, fn) {
  db.exec('BEGIN IMMEDIATE');
  try {
    const result = fn();
    db.exec('COMMIT');
    return result;
  } catch (err) {
    try {
      db.exec('ROLLBACK');
    } catch {
      /* 回滚失败不覆盖原始异常 */
    }
    throw err;
  }
}
