// 后端命令的类型化封装 —— 前端访问 Rust 侧的唯一入口。
//
// 这一层只做「名字 → 命令」的映射与类型标注，不含任何业务逻辑与 DOM 操作：
// 界面代码永远不直接写 `invoke('k2a_xxx')`，否则命令改名时会在各处静默失效
// （`invoke` 的字符串参数没有编译期检查）。窗口按钮与贴靠上报的命令名不在这里，
// 它们属于 `ui/shell/titlebar` 的窗口契约。
import { invoke } from '@tauri-apps/api/core';

import type {
  AccountInfo,
  AccountsView,
  CloudDevices,
  CodexImportSummary,
  CodexRemoveResult,
  CodexRestartResult,
  CodexScan,
  CopyKind,
  LoginMethod,
  LoginSession,
  LoginSite,
  ModelsState,
  PoolStatus,
  PreferencesState,
  ProxyAccess,
  ProxyStatus,
  RequestLogEntry,
  RevealTarget,
  SidecarStatus,
  TraeScan,
  UpdateSourceState,
  UsageInfo,
  UsageMode,
  WorkbuddyImportSummary,
  WorkbuddyScan,
} from './types';

export const backend = {
  // ── 读取 ──────────────────────────────────────────────────────────────
  status: () => invoke<ProxyStatus>('k2a_status'),
  /**
   * 账号清单（纯本地扫描：登录目录 / 桌面端共享缓存 / kiro-cli 凭据库）。
   * 不含网络请求，进「账号」分区即可直接画出来。
   */
  accounts: () => invoke<AccountsView>('k2a_accounts_list'),
  models: () => invoke<ModelsState>('k2a_models'),
  access: () => invoke<ProxyAccess>('k2a_access'),
  usage: () => invoke<UsageInfo>('k2a_usage'),
  /**
   * 上次查询到的额度（纯本地读取，不发网络请求）。从未查过时为 null。
   *
   * 首屏用它把数值先画出来，随后后端在启动刷新里推来新值 —— 用户看到的是
   * 数字自己更新了一下，而不是一片空白等联网。
   */
  cachedUsage: () => invoke<UsageInfo | null>('k2a_cached_usage'),
  /** 最近请求日志（进程内环形缓冲，最新在前，最多 200 条）。 */
  requestLog: () => invoke<RequestLogEntry[]>('k2a_request_log'),

  // ── 代理生命周期 ──────────────────────────────────────────────────────
  start: (port?: number) => invoke<ProxyStatus>('k2a_start', { port: port ?? null }),
  stop: () => invoke<ProxyStatus>('k2a_stop'),
  refreshToken: () => invoke<ProxyStatus>('k2a_refresh_token'),

  // ── 账号管理 ──────────────────────────────────────────────────────────
  /**
   * 切换账号：落盘选择 → 清掉旧账号的模型/额度缓存 → 按原端口重启代理。
   * 返回切换后的状态；账号清单由调用方重新拉取（选中标记与可用性都可能变了）。
   */
  selectAccount: (id: string) => invoke<ProxyStatus>('k2a_account_select', { id }),
  /** 移除账号（登录账号 / CLI 副本）。桌面端由 IDE 管理，后端会拒绝。 */
  removeAccount: (id: string) => invoke<ProxyStatus>('k2a_account_remove', { id }),
  /** 联网识别一个账号的邮箱与套餐（getUsageLimits），结果写进后端身份缓存。 */
  identifyAccount: (id: string) => invoke<AccountInfo>('k2a_account_identify', { id }),
  /** 切换账号使用模式（落盘并按原端口重启代理，清掉会话绑定）。 */
  setUsageMode: (mode: UsageMode) => invoke<AccountsView>('k2a_usage_mode_set', { mode }),
  /** 保存账号列表顺序（拖拽重排；顺序轮询模式按它选号）。 */
  reorderAccounts: (ids: string[]) => invoke<AccountsView>('k2a_accounts_reorder', { ids }),

  // ── 云池（多池：可同时是主设备 / 从设备） ─────────────────────────────
  /** 读云池状态（全部绑定池，本地读取，不发网络请求）。 */
  poolStatus: () => invoke<PoolStatus>('k2a_pool_status'),
  /** 上传选中的「登录的账号」创建新云池：服务端颁发池 uuid，本机成为该池主设备。 */
  uploadPool: (accountIds: string[], serverUrl: string | null) =>
    invoke<PoolStatus>('k2a_pool_upload', { accountIds, serverUrl }),
  /** 用主设备分享的池 uuid 申请绑定新池（从设备）：首次需等主设备同意。 */
  bindPool: (uuid: string, serverUrl: string | null) =>
    invoke<PoolStatus>('k2a_pool_bind', { uuid, serverUrl }),
  /** 解绑指定池：主设备 deletePool=true 连服务端池一起删；从设备只能本机解绑。 */
  unbindPool: (uuid: string, deletePool: boolean) =>
    invoke<PoolStatus>('k2a_pool_unbind', { uuid, deletePool }),
  /** 立即 ping 指定池：服务端只读返回该池最新 token 列表（后台也会定时 ping 全部池）。 */
  syncPool: (uuid: string) => invoke<PoolStatus>('k2a_pool_sync', { uuid }),
  /** 主设备：读取某池的从设备列表（含待审批 / 已同意 / 已移除）。 */
  poolDevices: (uuid: string) => invoke<CloudDevices>('k2a_pool_devices', { uuid }),
  /** 主设备：同意（或恢复）某池的一个从设备。返回该池最新设备列表。 */
  approvePoolDevice: (uuid: string, deviceId: string) =>
    invoke<CloudDevices>('k2a_pool_approve_device', { uuid, deviceId }),
  /** 主设备：移除某池的一个从设备（对方下一次 ping 返回 401）。返回该池最新设备列表。 */
  removePoolDevice: (uuid: string, deviceId: string) =>
    invoke<CloudDevices>('k2a_pool_remove_device', { uuid, deviceId }),
  /** 主设备：给某池的一个从设备写备注（空串 = 清空）。返回该池最新设备列表。 */
  setPoolRemark: (uuid: string, deviceId: string, remark: string) =>
    invoke<CloudDevices>('k2a_pool_set_remark', { uuid, deviceId, remark }),
  /** 主设备：把本机新登录的账号添加到指定的主设备池。 */
  addPoolItems: (uuid: string, accountIds: string[]) =>
    invoke<PoolStatus>('k2a_pool_add_items', { uuid, accountIds }),
  /** 从设备：把本机「登录的账号」上传到主设备的云池（冲突时报错，不迁移本地凭据）。 */
  contributePoolItems: (uuid: string, accountIds: string[]) =>
    invoke<PoolStatus>('k2a_pool_contribute_items', { uuid, accountIds }),

  // ── 设备码登录（凭据写进 kiro2api 自有目录，不碰 Kiro IDE / CLI 的登录）────
  /** 发起登录并打开浏览器；结果走事件 `login://done` / `login://failed`。 */
  loginStart: (method: LoginMethod, startUrl?: string, region?: string) =>
    invoke<LoginSession>('k2a_login_start', {
      method,
      startUrl: startUrl ?? null,
      region: region ?? null,
    }),
  loginCancel: () => invoke<void>('k2a_login_cancel'),
  loginReopen: () => invoke<void>('k2a_login_reopen'),
  /**
   * 登录过的企业域（最近使用的在前）。
   *
   * 纯本地读：偏好里记下的历史 + 现有企业凭据里读得到的，不发网络请求。
   */
  loginSites: () => invoke<LoginSite[]>('k2a_login_sites'),

  // ── 模型 ──────────────────────────────────────────────────────────────
  // 只读的账户模型清单，同步走上游控制面，**不需要**代理在运行
  syncModels: () => invoke<ModelsState>('k2a_sync_models'),

  // ── 配置 ──────────────────────────────────────────────────────────────
  setPort: (port: number) => invoke<number>('k2a_set_port', { port }),

  // ── 密钥与复制 ────────────────────────────────────────────────────────
  copyAccess: (kind: CopyKind) => invoke<boolean>('k2a_copy_access', { kind }),
  /**
   * 复制一段任意文本（目前只有「点模型名复制」在用）。
   *
   * 与 `copyAccess` 分开是刻意的：那条路径按 `kind` 在后端组装接入片段、独占明文密钥的读取；
   * 这条只把前端递过来的字符串写进剪贴板，不接受 `kind`，因此也绕不过密钥门控。
   * 两条路都落在后端，是因为 WebView 里的 `navigator.clipboard` 在不同内核 / 权限下
   * 可用性不一致，而后端 `arboard` 这条路已经被接入信息的复制验证过了。
   */
  copyText: (text: string) => invoke<boolean>('k2a_copy_text', { text }),
  resetKey: () => invoke<ProxyAccess>('k2a_reset_key'),

  // ── WorkBuddy 接入管理 ────────────────────────────────────────────────
  /**
   * 把选中的模型写入 WorkBuddy 的自定义模型清单。只传模型 id：
   * 地址与密钥由后端从当前配置里取 —— 密钥不经过前端，与「复制」同一条纪律。
   */
  workbuddyImport: (models: string[]) =>
    invoke<WorkbuddyImportSummary>('k2a_workbuddy_import', { models }),
  /** 扫描 WorkBuddy 清单里指向本应用（host+端口匹配）的自定义模型。 */
  workbuddyList: () => invoke<WorkbuddyScan>('k2a_workbuddy_list'),
  /** 从 WorkBuddy 清单移除一个指向本应用的模型，返回移除条数。 */
  workbuddyRemove: (model: string) => invoke<number>('k2a_workbuddy_remove', { model }),
  /** 清空清单里指向本应用的全部条目（host+端口匹配），返回移除条数。 */
  workbuddyClear: () => invoke<number>('k2a_workbuddy_clear'),

  // ── Codex 接入管理 ─────────────────────────────────────────────────────
  /**
   * 接入 Codex：写 provider 表（含密钥 `experimental_bearer_token`）、激活它，
   * 并按传入的模型清单维护目录文件与顶层默认 model（空清单 = 撤目录）。
   * auth.json 是 Codex 官方登录态的地盘，一概不写。
   * 地址与密钥由后端从当前配置里取 —— 密钥不经过前端，与「复制」同一条纪律。
   */
  codexImport: (models: string[]) => invoke<CodexImportSummary>('k2a_codex_import', { models }),
  /** 扫描 Codex 配置里指向本应用（host+端口匹配）的 provider。 */
  codexList: () => invoke<CodexScan>('k2a_codex_list'),
  /** 移除指向本应用的 Codex provider（含顶层选择与密钥），并回报 Codex 是否在跑。 */
  codexRemove: () => invoke<CodexRemoveResult>('k2a_codex_remove'),
  /**
   * 强制重启 Codex 桌面应用：结束其进程树后按包装身份重新拉起。
   * Codex 只在启动时读一次配置，接入 / 清空后的变更要重启才生效。
   */
  codexRestart: () => invoke<CodexRestartResult>('k2a_codex_restart'),

  // ── Trae 接入管理 ──────────────────────────────────────────────────────
  /** 扫描 Trae 云端配置里指向本应用（密钥匹配）的自定义模型（会读本机 Trae 登录态并发一次请求）。 */
  traeScan: () => invoke<TraeScan>('k2a_trae_scan'),
  /** 让 Trae 里的本应用模型与传入清单一致：缺的添加、地址/密钥不同的更新、未勾选的删除。 */
  traeApply: (models: string[]) => invoke<TraeScan>('k2a_trae_apply', { models }),
  /** 取消 Trae 接入：删除 Trae 里全部指向本应用的自定义模型。 */
  traeRemove: () => invoke<TraeScan>('k2a_trae_remove'),

  // ── 更新下载源 ────────────────────────────────────────────────────────
  /**
   * 读当前的下载源设置（纯本地，读配置 + 内存里那条「本次实际使用」记录）。
   */
  updateSource: () => invoke<UpdateSourceState>('k2a_update_source_get'),
  /**
   * 切换更新下载源。后端会校验 id、落盘，并丢掉清单缓存 ——
   * 所以调用方拿到返回值之后应当立刻重新检查一次更新，那时走的才是新线路。
   */
  setUpdateSource: (id: string) => invoke<UpdateSourceState>('k2a_update_source_set', { id }),
  /** 读定时更新开关（纯本地读取，未配置时后端返回默认开启）。 */
  autoUpdateGet: () => invoke<boolean>('k2a_auto_update_get'),
  /** 切换定时更新开关并落盘；返回生效后的值。 */
  autoUpdateSet: (enabled: boolean) => invoke<boolean>('k2a_auto_update_set', { enabled }),

  // ── 默认值（思考级别 / 上下文大小）────────────────────────────────────
  /**
   * 读两个默认值：当前选择与全部候选。选项表由后端给，前端不另存一份。
   */
  preferences: () => invoke<PreferencesState>('k2a_preferences_get'),

  // ── Claude 出站依赖（Electron sidecar）────────────────────────────────
  /** 读出站依赖状态（纯本地：清单 + 目录探测 + sidecar 健康检查）。 */
  sidecarStatus: () => invoke<SidecarStatus>('k2a_sidecar_status'),
  /**
   * 启动安装（下载 → 校验 → 解压 → 自检）。命令立即返回，进度与结果走事件：
   * `sidecar://progress` / `sidecar://done` / `sidecar://failed`。
   */
  sidecarInstall: () => invoke<SidecarStatus>('k2a_sidecar_install'),
  /**
   * 改默认思考级别。返回值是写盘之后的状态，界面直接用它重绘。
   * 已接管的 Codex 模型目录会跟着重写一次（Codex 下次启动生效）。
   */
  setDefaultEffort: (effort: string) =>
    invoke<PreferencesState>('k2a_set_default_effort', { effort }),
  /** 改默认上下文大小（token）。同样会同步已接管的 Codex 目录。 */
  setContextWindow: (tokens: number) =>
    invoke<PreferencesState>('k2a_set_context_window', { tokens }),

  // ── 系统 ──────────────────────────────────────────────────────────────
  reveal: (path: RevealTarget) => invoke<void>('k2a_reveal', { path }),
  quit: () => invoke<void>('k2a_quit_app'),
};

/**
 * 哪些复制类型需要明文密钥。
 *
 * ⚠️ 这是前端决定「按钮是否可点」的唯一判据，必须与 Rust 侧 `kind_needs_key` 完全一致：
 * 一旦漂移就会出现「按钮可点但点了报错」或「按钮禁用但其实能复制」。
 */
const KEY_DEPENDENT_KINDS: ReadonlySet<string> = new Set([
  'api_key',
  'anthropic_env',
  'anthropic_json',
  'openai_env',
  'openai_json',
]);

export function copyKindNeedsKey(kind: CopyKind): boolean {
  return KEY_DEPENDENT_KINDS.has(kind);
}
