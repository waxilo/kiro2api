// 容器进程入口：把 node:http 适配成 fetch(request, env) 形状，和 cred-broker 保持同构。
//
// 两个健康检查各有各的人：
//   /healthz    → compose healthcheck，真的查一次库（SELECT 1）
//   /v1/health  → 对外探活，只回服务器时间，按设计不查库
//
// 没有后台任务：续签由主设备在本地完成并上传，服务端 ping 只做读取（见 pool.js）。
import { createServer } from 'node:http';
import worker from './index.js';
import { createDatabase, dbPathFromEnv } from './db.js';
import { ensureSchema } from './schema.js';

const PORT = Number(process.env.PORT || 8787);
const HOST = process.env.HOST || '0.0.0.0';
// 一池上限 200 条、每条是 token JSON（几 KB）+ 可选的 IdC 注册文件。8MB 远超合法请求，
// 又挡住「一个超大 body 被完整读进内存再 JSON.parse」。
const MAX_BODY_BYTES = 8_000_000;

const env = { ...process.env };
const dbPath = dbPathFromEnv(env);
const db = createDatabase(dbPath);
env.DB = db;
ensureSchema(db);

function requestUrl(req) {
  const host = req.headers.host || `127.0.0.1:${PORT}`;
  return `http://${host}${req.url || '/'}`;
}

async function readBody(req) {
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) {
      const err = new Error('payload too large');
      err.statusCode = 413;
      throw err;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

async function toWebRequest(req) {
  const headers = new Headers();
  for (const [k, v] of Object.entries(req.headers)) {
    if (v === undefined) continue;
    for (const item of Array.isArray(v) ? v : [v]) headers.append(k, item);
  }
  const method = req.method || 'GET';
  const init = { method, headers };
  if (method !== 'GET' && method !== 'HEAD') {
    const body = await readBody(req);
    if (body.length) init.body = body;
  }
  return new Request(requestUrl(req), init);
}

async function handleApi(req, res) {
  const request = await toWebRequest(req);
  const response = await worker.fetch(request, env);
  const headers = Object.fromEntries(response.headers.entries());
  res.writeHead(response.status, headers);
  if (request.method === 'HEAD' || response.status === 204) return res.end();
  res.end(Buffer.from(await response.arrayBuffer()));
}

function handleHealth(res) {
  let dbOk = false;
  try {
    db.prepare('SELECT 1 AS ok').get();
    dbOk = true;
  } catch (err) {
    console.error('health_db_failed', String(err && err.message ? err.message : err));
  }
  res.writeHead(dbOk ? 200 : 503, { 'Content-Type': 'application/json; charset=utf-8' });
  res.end(JSON.stringify({ status: dbOk ? 'ok' : 'error', database: dbOk }));
}

const server = createServer((req, res) => {
  let pathname = '/';
  try {
    pathname = new URL(requestUrl(req)).pathname;
  } catch {
    /* 非法请求行按 / 处理，交给路由表回 404 */
  }
  const route = (async () => {
    if (pathname === '/healthz') return handleHealth(res);
    return handleApi(req, res);
  })();
  route.catch((err) => {
    const status = err && err.statusCode === 413 ? 413 : 500;
    console.error(
      'request_failed',
      JSON.stringify({ method: req.method, path: pathname, status, err: String(err) })
    );
    if (!res.headersSent) res.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8' });
    res.end(JSON.stringify({ error: status === 413 ? 'payload_too_large' : 'internal', now: Date.now() }));
  });
});

server.listen(PORT, HOST, () => {
  console.log('kiro2api-pool listening', JSON.stringify({ port: PORT, host: HOST, db: dbPath }));
});

// docker stop 发 SIGTERM：停止接单、等在途请求收尾，再关库。
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.on(sig, () => {
    console.log('shutdown', JSON.stringify({ signal: sig }));
    server.close(() => {
      try {
        db.close();
      } catch {
        /* ignore */
      }
      process.exit(0);
    });
    setTimeout(() => process.exit(0), 8000).unref();
  });
}
