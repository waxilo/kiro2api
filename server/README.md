# kiro2api-pool（服务端）

跨机器共用同一批 Kiro 账号的**云池**，带**主设备 / 从设备**权限模型。服务端只做**存储与分发**，
不碰 Kiro 上游 —— 续签由主设备在本地完成后上传：

- **主 / 从按池区分**：同一台设备可以绑定多个池（既是某些池的主设备，也是另一些池的从设备）；
  每个池独立一个 `uuid` + 独立主设备令牌与从设备列表，服务端接口全部按池 `uuid` 寻址。
- **主设备**：上传账号列表创建池（`POST /v1/pool`），服务端颁发池 `uuid` 与 `masterToken`
  （明文只在创建响应里出现一次，库里只存 SHA-256）。主设备凭 `x-pool-master` 管理云端账号增删、
  审批 / 移除从设备、删池。
- **从设备**：用池 `uuid` 申请绑定（`POST /v1/pool/:uuid/join`）→ 进入 `pending` 等待主设备同意
  → 同意后凭 `x-pool-device: <deviceId>` 正常 ping / 取件。**首次绑定必须主设备同意**。
- **移除即拒绝**：主设备移除从设备后，该设备的 ping 返回 `401 {"error":"device_removed"}`，
  重新申请绑定也是 401（主设备要放行需在管理里「重新同意」）。
- **续签只在主设备做**：Kiro 的 `refreshToken` 是单链轮换（刷一次换新，上游只认最新那条）。
  主设备（桌面端）在本地续签池里的账号，续签成功后把新令牌 upsert 回
  `POST /v1/pool/:uuid/items`；从设备不续签、不上传续签令牌，只定时 `ping` 取回整池**最新 token 列表**（
  已同意的从设备可把本机 kiro2api 登录账号上传进池：服务端允许新增条目，上传后由主设备统一续签）。
  这样多台机器不会各刷一次把彼此的链顶死。
- **令牌不可用标记（401）**：任一客户端（主设备或已同意从设备）用池里的令牌打上游收到 401，
  就调 `POST /v1/pool/:uuid/items/invalid` 把这条令牌标成不可用（服务端只存哈希，报告里带
  `token ≠ 云端当前令牌` 的过期报告会被忽略，不会误伤新令牌）。之后任何客户端上传一条
  **不一样**的令牌都会覆盖并清掉标记（重传同一条坏令牌不会）；从设备的 `POST /items` 只在这种
  覆盖场景被放行。`ping` / `GET` 返回的条目带 `invalid: true` / `invalid_at` / `invalid_by`。
- **服务端无上游**：`ping` 是纯读取（只更新 `last_seen_at` 与审计事件），不访问 Kiro 上游，
  也没有常驻后台任务。

---

## Docker 部署与远程域名访问

服务端默认作为**远端云池**被客户端以域名访问（与 WorkBuddy 助手的远端池同一套模式）：
客户端默认地址是 `https://kiro-pool.sloan.dpdns.org`，不是本机回环地址。

```bash
cd server
docker compose up -d --build        # 或 npm run up（容器接入共享网关 gw_default）
curl https://kiro-pool.sloan.dpdns.org/v1/health   # 远程入口（HTTPS 域名，经共享网关）
curl http://127.0.0.1:8787/v1/health               # 本机调试入口（仅 127.0.0.1）
```

- `docker-compose.yml` 把容器挂到外部网络 `gw_default`（共享网关 `../gw`），网关侧登记
  `kiro-pool.sloan.dpdns.org → kiro2api-pool:8787`（`gw/conf.d/kiro-pool.conf`），
  Cloudflare 隧道通配 `*.sloan.dpdns.org` 自动覆盖该域名，TLS 由网关 / Cloudflare 终止。
- 没有共享网关的机器：先 `docker network create gw_default`（或删掉 compose 里的 `networks` 段），
  只通过 `http://127.0.0.1:8787` 本地访问；桌面端把服务地址手动改成对应地址即可。
- 远程调用一律走 HTTPS 域名；`127.0.0.1:8787` 只作本机调试 / 自建反代上游。

| 变量 | 默认 | 说明 |
|---|---|---|
| `APP_BIND_ADDR` | `127.0.0.1` | 宿主机绑定地址；要给局域网/其它机器访问改成 `0.0.0.0`（建议前面套网关/TLS） |
| `APP_PORT` | `8787` | 宿主机端口 |
| `DB_PATH` | `/data/pool.sqlite` | 容器内 SQLite 路径，已挂到命名卷 `pool-data` |

- 镜像基于 `node:24-alpine`，**零第三方依赖**（用 Node 内置 `node:sqlite`），不需要 `npm install`。
- 数据只在卷里：`docker compose down`（不加 `-v`）不丢；换机器迁移备份 `pool.sqlite` 即可。
- 不用 Docker 时也可直接跑：`npm start`（需要 Node ≥ 22.5，`DB_PATH` 默认 `./data/pool.sqlite`）。

### 公网暴露

`uuid` + 设备凭据（`masterToken` 或从设备 `deviceId`）才决定能不能读到整池 token，
但 `uuid` 仍是申请绑定的入口，**服务必须放在 TLS 后面**。本机部署已挂共享网关
（`kiro-pool.sloan.dpdns.org` → `kiro2api-pool:8787`，HTTPS 由网关终止）；换机器部署时同样挂到
HTTPS 网关 / 隧道，不要在明文 HTTP 上直接暴露到公网。

---

## 接口

基础路径 `/v1`，请求/响应都是 JSON。机器标识走 `x-pool-actor` 头（或 body 的 `actor`），
**只进审计，不参与任何判断**。

鉴权头：

| 头 | 谁带 | 说明 |
|---|---|---|
| `x-pool-master` | 主设备 | 创建池时服务端返回的 `masterToken` |
| `x-pool-device` | 从设备 | 本机 `deviceId`（join 时登记，主设备同意后生效） |

| 方法 | 路径 | 鉴权 | 作用 |
|---|---|---|---|
| GET | `/healthz` | 无 | 容器健康检查（真的查一次库，给 compose 用） |
| GET | `/v1/health` | 无 | 探活，返回 `{ ok, now }`（不查库） |
| POST | `/v1/pool` | 无 | 新建一池：上传账号列表 → 返回池 `uuid` + `masterToken`（本机成为主设备） |
| POST | `/v1/pool/:uuid/join` | 无（uuid 即入口） | 从设备申请绑定：新设备 `202 pending`，已同意 `200 approved`，已移除 `401 device_removed` |
| POST | `/v1/pool/:uuid/ping` | master / 已同意从设备 | **只读**返回池里最新 token 列表（pong）；不续签、不碰上游 |
| GET | `/v1/pool/:uuid` | master / 已同意从设备 | 只读取件（排障用，不触发续签） |
| DELETE | `/v1/pool/:uuid` | master | 删池（所有绑定设备失效） |
| GET | `/v1/pool/:uuid/devices` | master | 设备列表（含 `pending` / `approved` / `removed`、设备名与备注） |
| POST | `/v1/pool/:uuid/devices/:deviceId/approve` | master | 同意（或恢复）一个从设备 |
| POST | `/v1/pool/:uuid/devices/:deviceId/remove` | master | 移除从设备（其 ping 从此 401） |
| POST | `/v1/pool/:uuid/devices/:deviceId/remark` | master | 给设备写备注 `{ "remark": "张三的 MacBook" }`（空串 = 清空） |
| POST | `/v1/pool/:uuid/items` | master / 已同意从设备 | 添加 / 更新云端账号（upsert）；主设备任意增改；从设备可新增账号，或覆盖「已标不可用且新令牌不同」的条目，其它已存在条目返回 `409 item_conflict`（整批拒绝） |
| POST | `/v1/pool/:uuid/items/invalid` | master / 已同意从设备 | 上报 `{ items: [{ key, access_token }] }`：把该令牌标为不可用（只存哈希；当前令牌已变则忽略） |
| POST | `/v1/pool/:uuid/items/remove` | master | 删除云端账号（按 `keys`） |

错误约定：

| 状态 | `error` | 含义 |
|---|---|---|
| 400 | `bad_json` / `bad_uuid` / `bad_item` / `bad_device` / `bad_keys` | 入参不合法 |
| 401 | `unauthorized` | 没带凭据，或 `masterToken` 不对 |
| 401 | `pending_approval` | 从设备的绑定申请还没被主设备同意 |
| 401 | `device_removed` | 从设备已被主设备移除（ping / join 都会是它） |
| 401 | `device_not_registered` | 从设备还没 join 过 |
| 401 | `master_required` | 管理接口 / 删池仅主设备可调 |
| 409 | `item_conflict` | 从设备上传的条目与池内已有有效账号冲突（`keys` 列出冲突 key），整批未写入 |
| 404 | `gone` | 池不存在 / 已被删 |
| 404 | `device_not_found` | 管理接口点名的从设备不存在 |

`ping` 成功时 `200`，响应带 `role`：`"master"` 或 `"device"`，并附带池内设备目录
（`master` / `devices`：主设备 + 已同意从设备，含设备名与备注）；`401 pending_approval` 等拒绝响应
也带 `master`，等待审批的从设备据此显示「等待主设备 xxx 同意」。

`uuid` 不存在 / 被删统一返回 `404 {"error":"gone"}`（鉴权在存在性之后判定，所以删池后从设备也能
识别为「池没了」并自行解绑；被移除设备在池仍存在时稳定收到 `401 device_removed`）。

### 从设备申请（join）

```
POST /v1/pool/:uuid/join
{ "deviceId": "3f2c1a9e7b4d", "deviceName": "书房 Mac", "actor": "kiro2api:3f2c1a9e7b4d" }
```

- 新设备 / 已 pending：`202 {"status":"pending","device":{…},"master":{"deviceId":"…","name":"主 Mac"}}`
- 已 approved：`200 {"status":"approved","device":{…},"master":{…}}`
- 已 removed：`401 {"error":"device_removed"}`（不会自动复活，需主设备在管理页重新同意）

`deviceId` 只允许 `[A-Za-z0-9._:-]`，最长 128；`deviceName` 最长 80（设备自报，取主机名）；
`remark` 最长 120（主设备维护，去控制字符并折叠空白；空串即清空）。设备对象形如：

```jsonc
{
  "deviceId": "3f2c1a9e7b4d",
  "name": "书房 Mac",          // 设备名：设备自己上报
  "remark": "张三的 MacBook",   // 备注：主设备在云端管理里填
  "status": "approved",
  "createdAt": 1766456000000, "approvedAt": 1766456100000,
  "removedAt": null, "lastSeenAt": 1766456200000
}
```

### ping / pong

```
POST /v1/pool/:uuid/ping
headers: x-pool-master: <masterToken>   （主设备）
     或  x-pool-device: <deviceId>      （已同意从设备）
body: { "actor": "kiro2api:<设备 id>" }

200 {
  "pong": true,
  "role": "master",                    // 或 "device"
  "items": [ /* 池里最新 token 列表 */ ],
  "version": 3,
  "master": { "deviceId": "master-01", "name": "主 Mac" },
  "devices": [                         // 池内设备目录：主设备 + 已同意从设备
    { "deviceId": "master-01", "name": "主 Mac", "remark": "", "role": "master" },
    { "deviceId": "3f2c1a9e7b4d", "name": "书房 Mac", "remark": "张三的 MacBook", "role": "device" }
  ],
  "now": 1766456000000
}
```

- `devices` 只含主设备与**已同意**的从设备（待审批 / 已移除的只在主设备的 `GET /devices` 里可见）。
- 从设备用 `devices` 里自己那行的 `remark` 当「我的备注」；主设备看自己恒为空。
- `ping` 不再有 `refreshed` / `errors`：服务端不续签。条目只在主设备调用 `POST /items` 上传新令牌
  （主设备本地续签完成 / 增删账号）或有人上报令牌不可用时变化，`version` 随变化 +1。
- 每条条目带 `invalid: true|false`、`invalid_at`、`invalid_by`：`invalid: true` 表示这条令牌被
  某台设备用出 401 并已标记不可用，客户端应跳过显示 / 等主设备续签新令牌；上传一条不同的
  新令牌即自动清掉标记（同一条坏令牌重传仍保持不可用）。
- 续签由主设备桌面端完成（social → `prod.us-east-1.auth.desktop.kiro.dev/refreshToken`；
  IdC → `oidc.{region}.amazonaws.com/token`，用条目里的 `registration.clientId/clientSecret`），
  成功后把整条更新后的条目 upsert 回 `/items`。

### 条目结构

上传的每条账号（规范化后的形状）：

```jsonc
{
  "key": "alice@example.com",        // 跨机身份锚点（必填；缺省按 email → profileArn 兜底）
  "label": "alice@example.com",
  "email": "alice@example.com",
  "region": "us-east-1",
  "auth_method": "social",           // IdC / social
  "provider": "BuilderId",
  "profile_arn": "arn:aws:...",
  "access_token": "…",
  "refresh_token": "…",
  "expires_at": 1798027200000,       // 毫秒；由 token.expiresAt 解析
  "rt_expires_at": null,             // IdC 注册文件到期（毫秒）
  "token": { /* 原样保存 kiro-auth-token.json（去掉 cachePath） */ },
  "registration": {                  // IdC 才有：clientId / clientSecret / expiresAt
    "clientId": "…", "clientSecret": "…", "expiresAt": "…"
  },
  "updated_at": null
}
```

- 两个 token 都为空的条目会被丢弃；单条 payload 上限 256KB，一池最多 200 条。
- `token` 与 `registration` 是主设备续签需要的全部信息（服务端只原样存着 + 分发给从设备）。

### curl 示例：主从完整流程

```bash
BASE=https://kiro-pool.sloan.dpdns.org   # 本机调试可改回 http://127.0.0.1:8787

# 1) 主设备上传账号列表 → 拿到池 uuid 与 masterToken
curl -s -X POST $BASE/v1/pool -H 'content-type: application/json' -d '{
  "deviceId": "master-01",
  "deviceName": "主 Mac",
  "actor": "kiro2api:master-01",
  "items": [{
    "key": "alice@example.com",
    "email": "alice@example.com",
    "token": {
      "accessToken": "AT…", "refreshToken": "RT…",
      "expiresAt": "2026-12-23T12:00:00.000Z",
      "authMethod": "social", "provider": "BuilderId", "region": "us-east-1"
    }
  }]
}'
# → 201 {"uuid":"…","masterToken":"…","version":0,"count":1,"now":…}

UUID=<上面的 uuid>
MASTER=<上面的 masterToken>

# 2) 主设备 ping：pong 回最新 token 列表
curl -s -X POST $BASE/v1/pool/$UUID/ping -H 'content-type: application/json' \
  -H "x-pool-master: $MASTER" -d '{"actor":"kiro2api:master-01"}'

# 3) 从设备申请绑定 → 202 pending；未同意前 ping 是 401 pending_approval
curl -s -X POST $BASE/v1/pool/$UUID/join -H 'content-type: application/json' \
  -d '{"deviceId":"slave-01","deviceName":"书房 Mac"}'
curl -s -X POST $BASE/v1/pool/$UUID/ping -H 'content-type: application/json' \
  -H "x-pool-device: slave-01" -d '{}'
# → 401 {"error":"pending_approval"}

# 4) 主设备查看设备列表并同意
curl -s $BASE/v1/pool/$UUID/devices -H "x-pool-master: $MASTER"
curl -s -X POST $BASE/v1/pool/$UUID/devices/slave-01/approve -H "x-pool-master: $MASTER"
# 主设备给从设备写备注（可选）
curl -s -X POST $BASE/v1/pool/$UUID/devices/slave-01/remark -H 'content-type: application/json' \
  -H "x-pool-master: $MASTER" -d '{"remark":"张三的 MacBook"}'
# 同意后从设备 ping → 200 pong（带 master 与 devices 目录，含设备名与备注）

# 5) 主设备管理云端账号：添加 / 删除 / 上传续签后的新令牌（同一个 /items upsert）
curl -s -X POST $BASE/v1/pool/$UUID/items -H 'content-type: application/json' \
  -H "x-pool-master: $MASTER" -d '{"items":[{ /* 另一条账号，或续签后的整条条目 */ }]}'
curl -s -X POST $BASE/v1/pool/$UUID/items/remove -H 'content-type: application/json' \
  -H "x-pool-master: $MASTER" -d '{"keys":["alice@example.com"]}'
# 5b) 任一设备上报「这条令牌 401」→ 标记不可用；随后用不同的新令牌上传即可覆盖清零
curl -s -X POST $BASE/v1/pool/$UUID/items/invalid -H 'content-type: application/json' \
  -H 'x-pool-device: slave-01' -d '{"items":[{"key":"alice@example.com","access_token":"AT-1"}]}'
# → {"ok":true,"marked":1,"results":[{"key":"alice@example.com","result":"marked"}]}

# 6) 主设备移除从设备 → 该设备之后 ping 返回 401 device_removed
curl -s -X POST $BASE/v1/pool/$UUID/devices/slave-01/remove -H "x-pool-master: $MASTER"
curl -s -X POST $BASE/v1/pool/$UUID/ping -H 'content-type: application/json' \
  -H "x-pool-device: slave-01" -d '{}'
# → 401 {"error":"device_removed"}

# 7) 主设备删池（所有设备失效）
curl -s -X DELETE $BASE/v1/pool/$UUID -H "x-pool-master: $MASTER"
```

---

## 开发与测试

```bash
npm test          # node --test，22 条用例：规范化/建池/主从鉴权/join 审批/移除后 401/ping 只读/
                  # 设备备注与设备目录/令牌不可用标记与覆盖/管理接口增删账号/HTTP 路由
npm run dev       # 本地起服务（默认 ./data/pool.sqlite）
```

```
src/
  server.js   node:http 适配 + /healthz + 优雅退出
  index.js    未捕获异常收成 500
  pool.js     业务与路由（主从鉴权 / 审批 / SQLite 事务 / 设备目录与备注）
  db.js       node:sqlite 连接与事务辅助
  schema.js   表结构（启动时幂等建表 + 旧库补列）
test/
  pool.test.js
```
