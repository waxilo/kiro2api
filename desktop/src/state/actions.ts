// 动作编排：把「用户点了什么」翻译成「调哪些后端命令、状态怎么变、提示什么」。
//
// 分层约定（这是本次重构的核心约束之一）：
//   * 本文件**不碰 DOM**，不 import 任何 `ui/` 下的东西 —— 它只读写 store、调后端、发提示。
//   * 提示走 `useFeedback()` 注入的端口，而不是直接 import 一个 toast 实现。
//     这样「状态 → 表现」是单向的：状态层换一个宿主（测试、CLI）也不需要 DOM。
//   * 渲染完全不在这里发生：写入 store 后由外壳单点订阅触发重画。
import { listen } from '@tauri-apps/api/event';

import { englishOnly, errorText } from '../core/format';
import { backend } from '../core/ipc';
import type {
  AccountInfo,
  CopyKind,
  LoginMethod,
  ModelsState,
  PoolStatus,
  ProxyStatus,
  RequestLogEntry,
  RevealTarget,
  SidecarProgress,
  SidecarStatus,
  UsageInfo,
  UsageMode,
} from '../core/types';
import { updater } from '../services/updater';
import {
  blockingLabel,
  isPending,
  store,
  type AppState,
  type ModalId,
  type PendingAction,
  type ThirdPartyTab,
  type ViewId,
} from './app-state';

/** 表现层向状态层提供的反馈端口。 */
export interface Feedback {
  toast(message: string, kind?: 'info' | 'error'): void;
}

// 默认实现是空操作：动作在挂载反馈之前被调用时静默丢弃提示，而不是抛错。
let feedback: Feedback = { toast: () => undefined };

export function useFeedback(next: Feedback): void {
  feedback = next;
}

/**
 * 动作名。集中在这里，是因为视图也要用它们 —— 按钮在「刷新凭据」进行中要写成
 * 「刷新中…」，它得知道正在跑的是不是自己那一个动作。两边各写中文字面量迟早会对不上。
 */
export const ACTION = {
  startProxy: '启动代理',
  stopProxy: '停止代理',
  refreshToken: '刷新凭据',
  syncModels: '同步模型',
  queryUsage: '查询额度',
  resetKey: '重置密钥',
  savePort: '保存端口',
  workbuddyApply: '应用 WorkBuddy 变更',
  workbuddyClear: '清空 WorkBuddy 接入',
  codexApply: '应用 Codex 变更',
  codexRemove: '取消 Codex 接入',
  codexRestart: '重启 Codex 应用',
  traeApply: '应用 Trae 变更',
  traeRemove: '取消 Trae 接入',
  setDefaults: '更新默认值',
  login: '发起登录',
  selectAccount: '切换账号',
  setUsageMode: '切换使用模式',
  reorderAccounts: '调整账号顺序',
  removeAccount: '移除账号',
  identifyAccount: '识别账号',
  poolUpload: '上传到云池',
  poolContribute: '上传账号到云池',
  poolBind: '绑定云池',
  poolSync: 'ping 云池',
  poolUnbind: '解绑云池',
  poolDelete: '删除云池',
  cloudAddAccounts: '添加账号到云池',
  cloudRemoveItem: '从云池删除账号',
  cloudApproveDevice: '同意从设备',
  cloudRemoveDevice: '移除从设备',
  cloudSetRemark: '保存设备备注',
} as const;

/**
 * 动作的占用范围。
 *
 * - `global`：会改配置的动作（启停代理、端口、重置密钥、同步模型）。
 *   这类动作同时只允许跑一个 —— 两个都改配置，谁赢取决于执行顺序，不如干脆排队。
 * - `scoped`：只影响自己那一块的动作（刷新凭据、查询额度）。它们不参与全局门控，
 *   可以和别的动作并行；等的是网络，把整页锁住没有任何收益。
 */
type Scope = 'global' | 'scoped';

/**
 * 各动作的占用范围。集中在这里，是因为**视图也要用它** —— 别处有改配置的动作在跑时，
 * 只有同样会改配置的按钮才该被标成「暂时不能做」；只读的那两个照常可用。
 * 让视图各自去记「我这个动作是什么范围」，改一处就会漂一半。
 *
 * 没登记的动作按 `global` 处理：宁可多挡一下，也不要让两个改配置的动作并排跑。
 */
const ACTION_SCOPE: Record<string, Scope> = {
  [ACTION.startProxy]: 'global',
  [ACTION.stopProxy]: 'global',
  [ACTION.syncModels]: 'global',
  [ACTION.resetKey]: 'global',
  [ACTION.savePort]: 'global',
  [ACTION.refreshToken]: 'scoped',
  [ACTION.queryUsage]: 'scoped',
  // 发起登录只等上游 OIDC 两次请求，不改配置；真正换凭据发生在后台轮询成功之后
  [ACTION.login]: 'scoped',
  // 切换 / 移除账号会改「代理用谁」并按原端口重启代理，属于改配置
  [ACTION.selectAccount]: 'global',
  // 使用模式同样会改调度配置并重启代理；拖拽排序只改顺序，同属写配置
  [ACTION.setUsageMode]: 'global',
  [ACTION.reorderAccounts]: 'global',
  [ACTION.removeAccount]: 'global',
  // 识别只读上游一次（不落配置，除身份缓存），与查询额度同类
  [ACTION.identifyAccount]: 'scoped',
  // 云池里：上传 / 绑定 / 解绑会改本机绑定关系，按改配置排队；
  // ping 只拉一次最新 token 并落盘凭据，和「刷新凭据」同类，不占用全局门控
  [ACTION.poolUpload]: 'global',
  [ACTION.poolContribute]: 'global',
  [ACTION.poolBind]: 'global',
  [ACTION.poolUnbind]: 'global',
  [ACTION.poolDelete]: 'global',
  [ACTION.poolSync]: 'scoped',
  // 云端管理（仅主设备）：账号增删与设备审批都会改服务端池状态
  [ACTION.cloudAddAccounts]: 'global',
  [ACTION.cloudRemoveItem]: 'global',
  [ACTION.cloudApproveDevice]: 'global',
  [ACTION.cloudRemoveDevice]: 'global',
  [ACTION.cloudSetRemark]: 'global',
};

/** 这个动作的占用范围。 */
export function actionScope(label: string): Scope {
  return ACTION_SCOPE[label] ?? 'global';
}

/**
 * 单个动作最多占用界面多久。超过就解锁并报错，而不是一直灰着。
 *
 * 后端命令各自都有超时（最长的凭据刷新是 30 秒的 HTTP），所以 45 秒只会在**响应回不来**
 * 时才触发 —— 实测出现过这种情况：后端早就把新凭据写好并 emit 了事件，页面上的 promise
 * 却迟迟不落地（窗口被最小化/遮挡时 Chromium 会节流任务投递）。没有这道闸，一次没落地的
 * invoke 会把 `pending` 永久钉住：所有门控的按钮一起变灰、再点也被静默吞掉，
 * 只能重启应用。
 *
 * 局限也说清楚：页面处于后台时 `setTimeout` 本身也会被节流，所以「45 秒」在窗口最小化
 * 期间不精确 —— 它是保底闸门，不是精确定时器。窗口重新可见时另有一次状态补偿
 * （见 `ui/shell/shell.ts` 的 visibilitychange）。
 */
const ACTION_TIMEOUT_MS = 45_000;

// ── 基础 ────────────────────────────────────────────────────────────────

export function navigate(view: ViewId): void {
  // 顺带关掉概览弹窗：弹窗是「概览上的一个浮层」，换了分区它就没有落脚处了
  // （正常情况下遮罩会挡住导航，这里是兜底，例如将来键盘快捷键切页）。
  store.set({ view, modal: null });
  // 进入三方接入分区时拉一次扫描：两份配置用户随时可能手改，每次进分区都读一遍盘
  // （纯本地小文件），看到的一定是当下的状态。
  if (view === 'thirdparty') void loadThirdPartyScans();
  // 概览页的「最近请求」日志：首屏切换回来时补一次（之后靠 log://request 事件增量更新）
  if (view === 'overview') void loadRequestLog();
  // 账号同理：用户可能刚在 IDE / 终端里登录过，进分区就重新扫一遍
  if (view === 'accounts') void loadAccounts();
  // 云池页需要云池状态 + 账号清单（上传候选 / 云端账号）；读取都是本地的
  if (view === 'pool') {
    void loadPool();
    void loadAccounts();
  }
  // 云端管理仅主设备可见：先读池状态拿到角色，再拉从设备列表
  if (view === 'cloud') {
    void loadAccounts();
    void loadPool().then(() => loadCloudDevices());
  }
}

/**
 * 打开概览弹窗（可用模型 / 账户额度）。
 *
 * 纯界面状态：没有后端命令、没有耗时，因此不走 `run()` —— 它不该有忙碌语义，
 * 也不该被别处的动作门控挡住。
 */
export function openModal(modal: ModalId): void {
  store.set({ modal });
  // 登录弹窗要一份「登录过的域」：本地读一次，刚登录记下的那条这次就能选到
  if (modal === 'login') void loadLoginSites();
}

/** 关闭概览弹窗。已经是关着的时候什么都不做（避免一次无意义的重绘）。 */
export function closeModal(): void {
  const { modal, loginSession } = store.get();
  if (!modal) return;
  // 关掉登录弹窗 = 放弃这次登录：后台轮询没有界面可汇报了，留着只会在几分钟后
  // 冒出一条「验证码已过期」。
  if (modal === 'login' && loginSession) void backend.loginCancel();
  store.set({ modal: null, loginSession: null, loginSitesOpen: false });
}

/** 登录弹窗的输入（逐键写入 store，后台重绘不会把没提交的字弹回去）。 */
export function setLoginField(field: 'startUrl' | 'region', value: string): void {
  store.set(field === 'startUrl' ? { loginStartUrl: value } : { loginRegion: value });
}

/**
 * 拉取「登录过的域」。
 *
 * 失败按空表处理、不弹提示：这个列表只是省一次手输，读不到也算不上出错 ——
 * 为它弹一条 toast 反而会打断用户正在填的表单。
 */
async function loadLoginSites(): Promise<void> {
  try {
    store.set({ loginSites: await backend.loginSites() });
  } catch {
    store.set({ loginSites: [] });
  }
}

/** 展开 / 收起历史下拉。没有历史时什么也不做（按钮本来就不渲染）。 */
export function toggleLoginSites(): void {
  const { loginSites, loginSitesOpen } = store.get();
  if (!loginSites?.length) return;
  store.set({ loginSitesOpen: !loginSitesOpen });
}

/** 收起历史下拉（点别处、按 Escape、选中之后都走这里）。 */
export function closeLoginSites(): void {
  if (store.get().loginSitesOpen) store.set({ loginSitesOpen: false });
}

/**
 * 选中一条历史：**URL 与区域一起填**。
 *
 * 只填 URL 的话，用户挑回一个旧域、区域仍是上一个域的写法，登录会以
 * 「区域不对」失败 —— 两条本来就该一起变。
 */
export function pickLoginSite(startUrl: string, region: string): void {
  store.set({ loginStartUrl: startUrl, loginRegion: region, loginSitesOpen: false });
}

/** 同时拉 WorkBuddy 与 Codex 的扫描（都是纯本地读盘）。单个失败不影响另一个。 */
function loadThirdPartyScans(): Promise<void> {
  const tasks = [loadWorkbuddyScan(), loadCodexScan()];
  // Trae 扫描要读本机登录态并发一次云端请求：只在停在 Trae 页签且还没扫过时顺手补一次，
  // 之后的刷新由切页签与接入动作自己触发，避免每个动作收尾都多打一次网络请求。
  if (store.get().thirdPartyTab === 'trae' && store.get().traeScan === null) {
    tasks.push(loadTraeScan());
  }
  return Promise.all(tasks).then(() => undefined);
}

/**
 * 扫描 WorkBuddy 里指向本应用的自定义模型。失败只写 `error` 清掉旧结果，
 * 让分区就地呈现原因；不打断界面上其它部分。
 */
async function loadWorkbuddyScan(): Promise<void> {
  try {
    store.set({ workbuddyScan: await backend.workbuddyList() });
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/**
 * 扫描 Codex 配置里指向本应用的 provider。失败策略与 WorkBuddy 相同：
 * 分区就地呈现原因，不弹 toast。
 */
async function loadCodexScan(): Promise<void> {
  try {
    store.set({ codexScan: await backend.codexList() });
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/** 扫描 Trae 云端配置里指向本应用的模型。失败只写 `error`，不打断界面。 */
async function loadTraeScan(): Promise<void> {
  try {
    store.set({ traeScan: await backend.traeScan() });
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/** Trae 扫描里已接入的模型 id（去重）。 */
function traeIds(): string[] {
  return [...new Set((store.get().traeScan?.entries ?? []).map((entry) => entry.model))];
}

/**
 * 拉取账号清单。纯本地扫描（登录目录 / 桌面端缓存 / kiro-cli 库），失败就地提示。
 *
 * 拉完顺手做一轮「补身份」：缓存里没有邮箱的账号逐个问一次上游（见 `identifyMissing`）。
 * 这是唯一一处会联网的账号操作，因此刻意放在清单落地之后 —— 界面先有东西可看，
 * 名字再一个个补上，而不是白屏等网络。
 */
async function loadAccounts(): Promise<void> {
  try {
    store.set({ accounts: await backend.accounts() });
    void identifyMissing();
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/** 本会话里已经试过识别的账号。失败不重试：进一次账号页就等一轮 30 秒太贵。 */
const identified = new Set<string>();

/**
 * 拉取最近请求日志（进程内内存，纯本地）。读失败按空表处理、不提示 —— 它只是展示。
 */
async function loadRequestLog(): Promise<void> {
  try {
    store.set({ requestLog: await backend.requestLog() });
  } catch {
    store.set({ requestLog: [] });
  }
}

// ── 云池 ──────────────────────────────────────────────────────────────────

/**
 * 把云池状态写进 store，并推导「云端管理」的选中池与视图可见性：
 * 云端管理只对拥有至少一个主设备池的设备可见；一旦本机不再是任何池的主设备
 * （解绑 / 被移除 / 删除池），正停在 `cloud` 视图就回退到云池页。
 * 选中的主设备池消失时自动切到剩余的第一个主设备池，并清掉依赖它的界面状态。
 */
function poolDerived(
  next: PoolStatus,
  current: AppState,
): Pick<
  AppState,
  | 'pool'
  | 'view'
  | 'cloudPoolUuid'
  | 'cloudDevices'
  | 'cloudConfirmItemId'
  | 'cloudConfirmDeviceId'
  | 'cloudRemarkEdit'
> {
  const masters = next.pools.filter((pool) => pool.role === 'master');
  const keep =
    current.cloudPoolUuid !== null && masters.some((pool) => pool.uuid === current.cloudPoolUuid);
  const cloudPoolUuid = keep ? current.cloudPoolUuid : (masters[0]?.uuid ?? null);
  const poolChanged = cloudPoolUuid !== current.cloudPoolUuid;
  return {
    pool: next,
    view: current.view === 'cloud' && masters.length === 0 ? 'pool' : current.view,
    cloudPoolUuid,
    cloudDevices: masters.length === 0 || poolChanged ? null : current.cloudDevices,
    cloudConfirmItemId: null,
    cloudConfirmDeviceId: null,
    cloudRemarkEdit: masters.length === 0 ? null : current.cloudRemarkEdit,
  };
}

function applyPool(next: PoolStatus): void {
  store.set(poolDerived(next, store.get()));
}

/** 拉取云池状态（纯本地读取）。失败就地提示；界面按 `pool === null` 显示读取中。 */
async function loadPool(): Promise<void> {
  try {
    applyPool(await backend.poolStatus());
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/** 主设备：拉取当前选中主设备池的从设备列表（含待审批 / 已同意 / 已移除）。 */
async function loadCloudDevices(): Promise<void> {
  const { pool, cloudPoolUuid } = store.get();
  const target = pool?.pools.find(
    (item) => item.uuid === cloudPoolUuid && item.role === 'master',
  );
  if (!target) {
    store.set({ cloudDevices: null });
    return;
  }
  try {
    const devices = await backend.poolDevices(target.uuid);
    // 请求期间用户切到了别的池：丢弃过期响应，避免把 A 池的设备画到 B 池下面
    if (store.get().cloudPoolUuid === target.uuid) store.set({ cloudDevices: devices });
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/** 云端管理：切换要查看的主设备池。 */
export function selectCloudPool(uuid: string): void {
  const state = store.get();
  if (state.cloudPoolUuid === uuid) return;
  if (!state.pool?.pools.some((pool) => pool.uuid === uuid && pool.role === 'master')) return;
  store.set({
    cloudPoolUuid: uuid,
    cloudDevices: null,
    cloudAddSelected: null,
    cloudConfirmItemId: null,
    cloudConfirmDeviceId: null,
    cloudRemarkEdit: null,
  });
  void loadCloudDevices();
}

/** 可上传到云池的账号：只有本应用「登录的账号」。桌面端 / kiro-cli 的凭据归各自程序管。 */
export function uploadableAccounts(state: AppState): AccountInfo[] {
  return (state.accounts?.accounts ?? []).filter((account) => account.source === 'login');
}

/** 上传候选里当前勾选的账号 id（null = 默认全选）。 */
export function selectedPoolUploadIds(state: AppState): string[] {
  if (state.poolUploadSelected !== null) return state.poolUploadSelected;
  return uploadableAccounts(state).map((account) => account.id);
}

/** 从设备上传到某池：当前勾选的账号 id（null 或换池时 = 默认全选）。 */
export function selectedPoolContributeIds(state: AppState, uuid: string): string[] {
  if (state.poolContributeUuid === uuid && state.poolContributeSelected !== null) {
    return state.poolContributeSelected;
  }
  return uploadableAccounts(state).map((account) => account.id);
}

/** 云端管理页里勾选的「要添加到云池」的账号 id（null = 默认全选）。 */
export function selectedCloudAddIds(state: AppState): string[] {
  if (state.cloudAddSelected !== null) return state.cloudAddSelected;
  return uploadableAccounts(state).map((account) => account.id);
}

export function setPoolBindUuid(value: string): void {
  store.set({ poolBindUuid: value });
}

export function togglePoolUploadAccount(id: string): void {
  const current = new Set(selectedPoolUploadIds(store.get()));
  if (current.has(id)) current.delete(id);
  else current.add(id);
  store.set({ poolUploadSelected: [...current], poolConfirmDelete: null });
}

export function togglePoolContributeAccount(uuid: string, id: string): void {
  const state = store.get();
  const current = new Set(selectedPoolContributeIds(state, uuid));
  if (current.has(id)) current.delete(id);
  else current.add(id);
  store.set({ poolContributeUuid: uuid, poolContributeSelected: [...current] });
}

export function toggleCloudAddAccount(id: string): void {
  const current = new Set(selectedCloudAddIds(store.get()));
  if (current.has(id)) current.delete(id);
  else current.add(id);
  store.set({
    cloudAddSelected: [...current],
    cloudConfirmDeviceId: null,
    cloudConfirmItemId: null,
  });
}

export function cancelPoolDelete(): void {
  store.set({ poolConfirmDelete: null });
}

export function cancelCloudRemove(): void {
  store.set({ cloudConfirmItemId: null, cloudConfirmDeviceId: null });
}

/** 云端管理：开始编辑某台从设备的备注（输入框初值 = 当前备注）。 */
export function editCloudRemark(deviceId: string): void {
  const device = store.get().cloudDevices?.devices.find((item) => item.deviceId === deviceId);
  store.set({
    cloudRemarkEdit: { deviceId, value: device?.remark ?? '' },
    cloudConfirmDeviceId: null,
    cloudConfirmItemId: null,
  });
}

export function setCloudRemarkInput(value: string): void {
  const edit = store.get().cloudRemarkEdit;
  if (!edit) return;
  store.set({ cloudRemarkEdit: { ...edit, value } });
}

export function cancelCloudRemark(): void {
  store.set({ cloudRemarkEdit: null });
}

export async function uploadToPool(): Promise<void> {
  const state = store.get();
  const ids = selectedPoolUploadIds(state);
  if (!ids.length) {
    feedback.toast('请先勾选要上传的登录账号', 'error');
    return;
  }
  const before = new Set((state.pool?.pools ?? []).map((pool) => pool.uuid));
  await run(ACTION.poolUpload, async () => {
    const next = await backend.uploadPool(ids, null);
    applyPool(next);
    const created = next.pools.find((pool) => !before.has(pool.uuid));
    store.set({ poolUploadSelected: null });
    await loadAccounts();
    feedback.toast(created ? `云池已创建（本机为主设备）：${created.uuid}` : '云池已创建');
  });
}

/** 从设备：把勾选的本机登录账号上传到主设备的云池（上传后由主设备统一续签）。 */
export async function uploadToSlavePool(uuid: string): Promise<void> {
  const ids = selectedPoolContributeIds(store.get(), uuid);
  if (!ids.length) {
    feedback.toast('请先勾选要上传的登录账号', 'error');
    return;
  }
  await run(ACTION.poolContribute, async () => {
    const next = await backend.contributePoolItems(uuid, ids);
    applyPool(next);
    store.set({ poolContributeUuid: null, poolContributeSelected: null });
    await loadAccounts();
    feedback.toast(`已上传 ${ids.length} 个账号到云池`);
  });
}

export async function bindToPool(): Promise<void> {
  const uuid = store.get().poolBindUuid.trim();
  if (!uuid) {
    feedback.toast('请填写池 UUID', 'error');
    return;
  }
  await run(ACTION.poolBind, async () => {
    const next = await backend.bindPool(uuid, null);
    store.set({ poolBindUuid: '' });
    applyPool(next);
    await loadAccounts();
    const bound = next.pools.find((pool) => pool.uuid === uuid);
    feedback.toast(
      bound?.pending ? '已提交绑定申请，等待主设备同意' : '已绑定云池（本机为从设备）',
    );
  });
}

export async function syncPoolNow(uuid: string): Promise<void> {
  await run(ACTION.poolSync, async () => {
    const next = await backend.syncPool(uuid);
    applyPool(next);
    await loadAccounts();
    const pool = next.pools.find((item) => item.uuid === uuid);
    feedback.toast(pool?.note ?? '已 ping 云池');
  });
}

export async function unbindPool(uuid: string, deletePool: boolean): Promise<void> {
  await run(deletePool ? ACTION.poolDelete : ACTION.poolUnbind, async () => {
    const next = await backend.unbindPool(uuid, deletePool);
    applyPool(next);
    store.set({ poolConfirmDelete: null, poolUploadSelected: null });
    await loadAccounts();
    feedback.toast(deletePool ? '已删除云池并解绑' : '已在本机解绑该云池');
  });
}

/** 主设备：把勾选的本机登录账号追加到当前选中的主设备池。 */
export async function addCloudAccounts(): Promise<void> {
  const uuid = store.get().cloudPoolUuid;
  if (!uuid) {
    feedback.toast('请先选择一个主设备云池', 'error');
    return;
  }
  const ids = selectedCloudAddIds(store.get());
  if (!ids.length) {
    feedback.toast('请先勾选要添加到云池的登录账号', 'error');
    return;
  }
  await run(ACTION.cloudAddAccounts, async () => {
    const next = await backend.addPoolItems(uuid, ids);
    applyPool(next);
    store.set({ cloudAddSelected: null });
    await loadAccounts();
    feedback.toast(`已添加 ${ids.length} 个账号到云池`);
  });
}

/** 主设备：同意（或恢复）当前选中的主设备池里的一台从设备。 */
export async function approveCloudDevice(deviceId: string): Promise<void> {
  const uuid = store.get().cloudPoolUuid;
  if (!uuid) return;
  await run(ACTION.cloudApproveDevice, async () => {
    store.set({
      cloudDevices: await backend.approvePoolDevice(uuid, deviceId),
      cloudConfirmDeviceId: null,
    });
    feedback.toast('已同意该从设备接入');
  });
}

/** 主设备：保存（或清空）某台从设备的备注；备注会随 pong 目录带回给该设备自己。 */
export async function saveCloudRemark(): Promise<void> {
  const edit = store.get().cloudRemarkEdit;
  const uuid = store.get().cloudPoolUuid;
  if (!edit || !uuid) return;
  const remark = edit.value.trim();
  await run(ACTION.cloudSetRemark, async () => {
    const devices = await backend.setPoolRemark(uuid, edit.deviceId, remark);
    store.set({
      cloudDevices: devices,
      cloudRemarkEdit: null,
      cloudConfirmDeviceId: null,
      cloudConfirmItemId: null,
    });
    feedback.toast(remark ? '已保存设备备注' : '已清空设备备注');
  });
}

/** 主设备：移除当前池里的一台从设备（对方下一次 ping 会收到 401 并自动解绑）。 */
export async function removeCloudDevice(deviceId: string): Promise<void> {
  const uuid = store.get().cloudPoolUuid;
  if (!uuid) return;
  await run(ACTION.cloudRemoveDevice, async () => {
    store.set({
      cloudDevices: await backend.removePoolDevice(uuid, deviceId),
      cloudConfirmDeviceId: null,
    });
    feedback.toast('已移除该从设备，对方下一次 ping 将被拒绝');
  });
}

/** 主设备：从云池删除一个云端账号（服务端删除 + 清本机目录，所有设备下一轮 ping 生效）。 */
export async function removeCloudAccount(id: string): Promise<void> {
  await run(ACTION.cloudRemoveItem, async () => {
    store.set({ status: await backend.removeAccount(id), usage: null, cloudConfirmItemId: null });
    await loadAccounts();
    feedback.toast('已从云池移除账号');
  });
}

/**
 * 给还没有邮箱的账号补一次身份（串行，避免同时打多个 getUsageLimits）。
 *
 * 只对「现在可用」的账号做：令牌都过期的账号问上游必然失败，白白等满 30 秒超时。
 * 单个失败只影响那一行（继续显示「Builder ID 账号 · 3f2a」占位），不弹 toast ——
 * 用户没有发起这个动作，弹一串失败提示只会让他以为账号坏了。
 */
let identifying = false;

async function identifyMissing(): Promise<void> {
  if (identifying) return;
  identifying = true;
  try {
    await runIdentifyPass();
  } finally {
    identifying = false;
  }
}

async function runIdentifyPass(): Promise<void> {
  for (;;) {
    const state = store.get();
    if (state.view !== 'accounts') return;
    const account = state.accounts?.accounts.find(
      (item) => item.usable && !item.email && !identified.has(item.id),
    );
    if (!account) return;
    identified.add(account.id);
    // 只问「访问令牌仍然有效」的账号：过期但可续期的账号，getUsageLimits 会先续期，
    // 而续期会轮换 refreshToken —— 用户只是打开账号页看一眼，不该把 CLI / IDE 那边
    // 的登录顶掉。这类账号等用户真正选中它（或重新登录）之后再识别。
    const fresh =
      account.expiresAt !== null && new Date(account.expiresAt).getTime() - Date.now() > 60_000;
    if (!fresh) continue;
    try {
      const info = await backend.identifyAccount(account.id);
      const current = store.get().accounts;
      if (!current) return;
      store.set({
        accounts: {
          ...current,
          accounts: current.accounts.map((item) => (item.id === info.id ? info : item)),
        },
      });
    } catch {
      // 静默：这一行继续用占位名，用户在需要时可以点「刷新」重来
    }
  }
}

/**
 * 切换账号。后端会按原端口重启代理并清掉旧账号的模型/额度缓存，
 * 所以收尾的整体同步正好把「空清单 + 新 token」拉回来。
 */
export async function selectAccount(id: string): Promise<void> {
  await run(ACTION.selectAccount, async () => {
    // 额度必须显式清空：`refresh()` 里的 `usage ?? 缓存` 只用于「首屏填空白」，
    // 它会保留内存里的旧值 —— 换账号后那已经是上一个账号的数字了。
    store.set({ status: await backend.selectAccount(id), usage: null });
    await loadAccounts();
    const label =
      store.get().accounts?.accounts.find((account) => account.id === id)?.label ?? '新账号';
    feedback.toast(`已切换到 ${label}`);
  });
}

/** 使用模式的中文名（切换提示与账号页分段控件共用）。 */
export const USAGE_MODE_LABEL: Record<UsageMode, string> = {
  single: '单账号',
  sequential: '顺序轮询',
  credit: '积分轮询',
};

/** 切换账号使用模式。后端会落盘并按原端口重启代理，清掉旧模式的会话绑定。 */
export async function setUsageMode(mode: UsageMode): Promise<void> {
  await run(ACTION.setUsageMode, async () => {
    store.set({ accounts: await backend.setUsageMode(mode) });
    feedback.toast(`已切换为${USAGE_MODE_LABEL[mode]}模式`);
  });
}

/** 保存账号列表顺序（顺序轮询模式拖拽重排）。成功不提示，避免拖一下就弹一次。 */
export async function reorderAccounts(ids: string[]): Promise<void> {
  await run(ACTION.reorderAccounts, async () => {
    store.set({ accounts: await backend.reorderAccounts(ids) });
  });
}

/** 移除账号（登录账号 / CLI 副本）。桌面端由 IDE 管理，后端会拒绝并给出原因。 */
export async function removeAccount(id: string): Promise<void> {
  await run(ACTION.removeAccount, async () => {
    // 删掉的若正是当前账号，后端会清缓存并换下一条可用账号：额度同样不能留旧值
    store.set({ status: await backend.removeAccount(id), usage: null });
    await loadAccounts();
    feedback.toast('已移除账号');
  });
}

/** 扫描结果里已接入的模型 id（去重）。扫描还没回来时是空集。 */
function scanIds(): string[] {
  return [...new Set((store.get().workbuddyScan?.entries ?? []).map((entry) => entry.id))];
}

/**
 * Codex 目录里已接入的模型 id。目录指针被别家接管（foreign）或还没扫到时
 * 是空集 —— 那种状态下本应用不管理目录，勾选自然也从空集起算。
 */
function codexCatalogIds(): string[] {
  const scan = store.get().codexScan;
  return scan?.catalogState === 'ours' ? scan.catalogModels : [];
}

/**
 * 「搜索词只收 ASCII」这把尺子，两个搜索框（可用模型弹窗、三方接入分区）共用。
 *
 * 裁掉过东西就说一句：否则用户看到自己刚贴进去的字凭空消失，只会以为是坏了。
 */
function asciiOnly(query: string): string {
  const ascii = englishOnly(query);
  if (ascii !== query) {
    feedback.toast('模型名是英文，搜索框只接受 ASCII 字符');
  }
  return ascii;
}

/**
 * 更新「可用模型」弹窗的搜索词。
 *
 * 不走 `run()`：它是一次纯本地的重绘触发，没有后端命令、没有耗时、也不该有 `busy` 语义 ——
 * 被上一个动作的忙碌状态挡住、连打字都被吞掉，那才是真的糟。
 *
 * 「只收英文」这条现在**有两道**：搜索框本身是自绘的、不是可编辑元素，输入法压根不会启动
 * （中文候选词无从产生，单个按键在字段模块里就被 `englishOnly` 拒了，见
 * `ui/shared/english-field.ts`）；这里这道兜的是**粘贴**——整段文本是原样交上来的，
 * 由这里一把尺子量完，也由这里负责告诉用户裁掉了什么。
 */
export function setModelFilter(query: string): void {
  store.set({ modelFilter: asciiOnly(query) });
}

/** 更新「三方接入」分区的搜索词。分区不在时忽略：值没有归属地。 */
export function setWorkbuddyFilter(query: string): void {
  store.set({ workbuddyFilter: asciiOnly(query) });
}

/** 更新 Codex 网格的搜索词。语义与 `setWorkbuddyFilter` 相同。 */
export function setCodexFilter(query: string): void {
  store.set({ codexFilter: asciiOnly(query) });
}

/** 更新 Trae 网格的搜索词。语义与 `setWorkbuddyFilter` 相同。 */
export function setTraeFilter(query: string): void {
  store.set({ traeFilter: asciiOnly(query) });
}

/**
 * 拉取首屏所需的本地状态。失败只记进 `error`，不清空已有数据。
 *
 * 四个读取全是**本地**的（不发网络请求）：代理状态、接入信息、模型缓存、额度缓存。
 * 联网的部分（上游同步模型、查额度）由后端在启动后台刷新里做，拿到结果再用事件推过来 ——
 * 这样「打开应用」永远不会卡在网络上，界面先是缓存里的旧值，随后自己更新。
 */
export async function refresh(): Promise<void> {
  try {
    const [status, access, models, cachedUsage, prefs, sidecar, pool] = await Promise.all([
      backend.status(),
      backend.access(),
      backend.models(),
      backend.cachedUsage(),
      backend.preferences(),
      backend.sidecarStatus(),
      backend.poolStatus(),
    ]);
    const current = store.get();
    store.set({
      status,
      access,
      models,
      prefs,
      sidecar,
      ...poolDerived(pool, current),
      // 缓存只用来**填空白**，绝不覆盖已经拿到的新值：`refresh()` 会被每个动作在收尾时
      // 调用一次，而它读的是磁盘上那一份（可能比内存里的旧）。用 `??` 而不是直接赋值，
      // 语义就变成「首屏没有值时才拿缓存顶上」，不会把刚查回来的额度倒回旧数。
      usage: current.usage ?? cachedUsage,
      error: null,
    });
    announceSidecarHint();
    // 正在看「三方接入」分区时，把两份扫描也带上：它们同样只读本地盘。
    if (store.get().view === 'thirdparty') await loadThirdPartyScans();
    // 概览页的最近请求日志同理（纯内存读取，首屏/刷新时补一次）。
    if (store.get().view === 'overview') await loadRequestLog();
    // 账号页同理：扫描结果里带「哪个在用」，状态一变选中标记就可能过期
    if (store.get().view === 'accounts') await loadAccounts();
  } catch (error) {
    store.set({ error: errorText(error) });
  }
}

/**
 * 执行一个动作：登记「它在跑」→ 调后端 → 收尾。
 *
 * 占用范围由**动作名**查表得出（见上面的 `ACTION_SCOPE`），而不是由调用方传进来 ——
 * 视图那边判断「这颗按钮该不该标灰」用的也是同一张表，一处定义两处同源。
 *
 * 同名的动作不会重叠执行 ——「又点了一次」会被明确提示，而不是静默返回：用户以为「点了
 * 没反应」，真相是上一个还在跑。
 *
 * 无论成功失败都在最后刷新一次：凭据刷新、模型同步、代理启停都会连带改变多项状态。
 * 唯一例外是调用方已经拿到了完整的权威状态（见 `resync: false`）。
 */
export async function run(
  label: string,
  action: () => Promise<void>,
  options: { resync?: boolean } = {},
): Promise<void> {
  const { resync = true } = options;
  const blocking = actionScope(label) === 'global';

  const before = store.get();
  // 挡下这一次的两种理由：它自己已经在跑；或者它是改配置的动作、而另一个改配置的动作
  // 正在跑。提示里要说清楚是谁在跑，否则用户只知道「点了没反应」。
  const running = isPending(before, label)
    ? label
    : blocking
      ? blockingLabel(before)
      : null;
  if (running) {
    feedback.toast(`正在${running}，请稍候`, 'info');
    return;
  }

  const task: PendingAction = { label, blocking };
  // 顺手把上一次的错误清掉：它已经以 toast 播过了。不清的话，「同样的错误再来一次」
  // 会因为值没变而被 store 判定为「无变化」、连通知都不发，于是提示一声不响地消失。
  store.set({ pending: [...store.get().pending, task], error: null });

  let settled = false;
  let timedOut = false;
  // 出列只做一次：超时与正常结束都会走到这里。
  const depart = (): void => {
    if (settled) return;
    settled = true;
    store.set({ pending: store.get().pending.filter((item) => item !== task) });
  };

  const timer = setTimeout(() => {
    timedOut = true;
    depart();
    store.set({
      error: `${label}超时：${ACTION_TIMEOUT_MS / 1000} 秒内没有等到后端响应。命令可能仍在后台执行，可以直接重试。`,
    });
  }, ACTION_TIMEOUT_MS);

  try {
    await action();
    if (!timedOut) store.set({ error: null });
  } catch (error) {
    if (!timedOut) {
      // 文案里带上动作名：「重置密钥失败：请先停止代理…」比只有后半截清楚得多 ——
      // 失败现在只有 toast 这一个出口，信息缺一块就没别处可看了。
      store.set({ error: `${label}失败：${errorText(error)}` });
    }
  } finally {
    clearTimeout(timer);
    depart();
    // 超时后也要同步一次：命令可能其实已经落地，只是「回话」没回来
    if (resync) await refresh();
  }
}

// ── 动作实现 ────────────────────────────────────────────────────────────

/**
 * invoke 回话与后端事件的赛跑：哪边先落地就用哪边的载荷。
 *
 * 为什么要赛跑：回话和事件最终都投递进 WebView，但窗口最小化/被遮挡期间 WebView2
 * 会节流任务投递 —— 实测（kiro-debug.log 分阶段计时）后端 1.1 秒就刷新完凭据、
 * emit 了事件，回话却能迟到 45 秒以上。只等回话，45 秒闸门必然误报「超时」，
 * 而数据明明早就到了。事件在命令 return 前发出、载荷就是同一份结果，两边等价。
 *
 * `extra` 是第三条 contender（刷新凭据的轮询路，见 pollForRefreshedStatus）。
 * 它必须进**这一个** race：善后统一挂在结算的 finally 上 —— 若把它嵌套在外层
 * 再赛一次，内层 race 在轮询先赢时永不结算，挂在 finally 上的事件监听注销
 * 就永远不会执行，每刷一次漏一个监听。
 *
 * 其余善后：回话先赢时撤掉事件监听（包括「结算早于监听挂上」的窗口期）；
 * 事件先赢时，迟到的那份回话可能才 reject —— 提前挂上空 catch，别变成
 * unhandledrejection。真正两边都没到的死局仍由 `run()` 的闸门兜底。
 */
function raceWithEvent<T>(invoke: Promise<T>, eventName: string, extra?: Promise<T>): Promise<T> {
  let settled = false;
  let unlisten: (() => void) | undefined;
  const eventPromise = new Promise<T>((resolve) => {
    void listen<T>(eventName, (event) => resolve(event.payload)).then((off) => {
      if (settled) off();
      else unlisten = off;
    });
  });
  invoke.catch(() => {});
  const contenders: Promise<T>[] = [invoke, eventPromise];
  if (extra) contenders.push(extra);
  return Promise.race(contenders).finally(() => {
    settled = true;
    unlisten?.();
  });
}

/** 轮询间隔。后端实测 ~1.1s 完成；2s 一查跟得上，也不至于在节流期间堆积请求。 */
const REFRESH_POLL_MS = 2_000;

/**
 * 到期时间是否比基线新 —— 轮询判定「凭据确实换过了」的唯一依据。
 *
 * 基线取点击那一刻 store 里的旧值：后端 force_refresh 必产新 token，新到期时间必然更晚；
 * 反过来刷新还没写完（或失败）时读到的仍是旧值，继续等。没有基线（点之前就没有到期时间）
 * 时，只要读到了就算前进。
 */
function expiryAdvanced(next: string | null | undefined, baseline: string | null): boolean {
  if (!next) return false;
  if (!baseline) return true;
  return new Date(next).getTime() > new Date(baseline).getTime();
}

/**
 * 刷新凭据的轮询路：pending 期间每 2 秒主动读一次本地状态，到期时间前进即视为完成。
 *
 * 这是第三条结算通道，专治「窗口最小化时回话和事件一起被 WebView2 压住」的场景 ——
 * 被动投递不可信，但**新发起**的 invoke 实测能正常往返（45 秒闸门的 resync 就是这么
 * 活下来的）。轮询不依赖任何投递时序，把「知道刷新完成了」从投递层解耦出来。
 * 单跳失败（读状态出错）不结算，等下一跳；调用方在 race 落地后 cancel 掉定时器。
 */
function pollForRefreshedStatus(baseline: string | null): {
  promise: Promise<ProxyStatus>;
  cancel: () => void;
} {
  let timer: ReturnType<typeof setInterval> | undefined;
  const promise = new Promise<ProxyStatus>((resolve) => {
    timer = setInterval(() => {
      void backend.status().then(
        (status) => {
          if (expiryAdvanced(status.expiresAt, baseline)) resolve(status);
        },
        () => {},
      );
    }, REFRESH_POLL_MS);
  });
  return { promise, cancel: () => clearInterval(timer) };
}

/** 「已复制」在按钮上停留多久。短于一次犹豫，长于一次眨眼。 */
const COPIED_RESET_MS = 1600;

/**
 * 复制接入片段。成功反馈长在按钮上（见 `AppState.copiedKind`），
 * 失败仍然走 toast —— 失败要给出真实原因，不能只把按钮变红了事。
 */
async function copyToClipboard(kind: CopyKind): Promise<void> {
  try {
    const copied = await backend.copyAccess(kind);
    if (!copied) {
      feedback.toast('没有可复制的内容', 'error');
      return;
    }
    store.set({ copiedKind: kind });
    setTimeout(() => {
      if (store.get().copiedKind === kind) store.set({ copiedKind: null });
    }, COPIED_RESET_MS);
  } catch (error) {
    feedback.toast(errorText(error), 'error');
  }
}

/**
 * 复制模型名。
 *
 * 提示里带上名字本身，是因为「已复制」这句话在模型名长得很像的时候帮助有限
 * （`claude-opus-4-6` / `claude-opus-4-7`）—— 把名字念出来，用户能一眼确认没点错。
 */
async function copyModel(model: string): Promise<void> {
  if (!model) return;
  try {
    const copied = await backend.copyText(model);
    feedback.toast(copied ? `已复制模型名 ${model}` : '没有可复制的内容', copied ? 'info' : 'error');
  } catch (error) {
    feedback.toast(errorText(error), 'error');
  }
}

/**
 * 查询账户额度。
 *
 * 走 `run()`，但它在 `ACTION_SCOPE` 里登记为 `scoped`：只影响额度那一块
 * （自己的按钮写「查询中…」），不会把别处的按钮一起灰掉，也不会被别处的忙碌挡住。
 *
 * `resync: false` —— 结果本身就是权威状态，不需要再整体拉一遍本地状态。
 */
async function queryUsage(): Promise<void> {
  await run(
    ACTION.queryUsage,
    async () => {
      // 同刷新凭据：回话可能被节流压住，但命令在 return 前 emit 了同一份结果，
      // 赛跑着等，谁先到用谁 —— 事件先到时额度数字先亮出来，闸门不再空等。
      store.set({ usage: await raceWithEvent(backend.usage(), 'proxy://usage-updated') });
    },
    { resync: false },
  );
}

async function reveal(path: RevealTarget): Promise<void> {
  try {
    await backend.reveal(path);
  } catch (error) {
    feedback.toast(errorText(error), 'error');
  }
}

/**
 * 取消 Codex 接入（UI 上的「取消接入」按钮，空清单应用也走这里）。
 *
 * 后端有接管前的快照时**整份还原** config.toml；auth.json 不还原（里面的
 * ChatGPT token 会被 Codex 不停刷新），只清掉旧版残留的我们的密钥与
 * `auth_mode = "apikey"` —— 所以这里要区分「已还原」与「只是删掉」：老用户
 * （本次改动之前就接入过）没有快照，只能说「已清空」，说了「已还原」是骗人。
 *
 * 确有改动且 Codex 正在跑时挂出重启确认：Codex 只在启动时读配置，正在跑的
 * 那个还捧着旧配置；没在跑就没有「重启才生效」的问题，下次启动自然读新配置。
 */
async function clearCodex(): Promise<void> {
  await run(ACTION.codexRemove, async () => {
    const { removed, restored, codexRunning } = await backend.codexRemove();
    store.set({ codexChecked: null });
    const text = restored
      ? '已还原接管前的 Codex 配置'
      : removed
        ? '已清空 Codex 的接入配置'
        : '没有找到指向本应用的 Codex 配置';
    feedback.toast(text, removed ? 'info' : 'error');
    if (removed && codexRunning) store.set({ codexRestartPrompt: 'cleared' });
  });
}

// ── Claude 出站依赖（Electron sidecar）────────────────────────────────────

/** 每个应用会话只提示一次：不是错误，是不该沉默的「Claude 现在用不了」的原因。 */
let sidecarHintShown = false;

/** 依赖未就绪时给一次启动提示，指路「维护」页；已就绪或已提示过则沉默。 */
function announceSidecarHint(): void {
  const { sidecar } = store.get();
  if (!sidecar || sidecar.state === 'installed' || sidecarHintShown) return;
  sidecarHintShown = true;
  feedback.toast(
    sidecar.state === 'not-installed'
      ? 'Claude 出站依赖未安装，Claude 模型暂不可用。请到「维护」页的「出站运行时依赖」安装'
      : sidecar.state === 'needs-upgrade'
        ? `Claude 出站依赖需要升级到 v${sidecar.expectedVersion}，请到「维护」页更新`
        : 'Claude 出站依赖已损坏，请到「维护」页的「出站运行时依赖」重新安装',
    'info',
  );
}

/**
 * 启动出站依赖安装。
 *
 * 刻意不走 `run()`：安装是分钟级的下载（158MB），45 秒闸门必然误报「超时」；
 * 状态由 `sidecarInstalling` 自己承载，进度与结果全部走事件（见 bindBackendEvents），
 * 按钮的可用性也跟着它走 —— 与 `run()` 的 pending 门控是两套互不干扰的机制。
 * 后端命令层还有一道重入守卫，这里是给人话提示而不是静默吞掉。
 */
async function startSidecarInstall(): Promise<void> {
  if (store.get().sidecarInstalling) {
    feedback.toast('正在安装出站依赖，请稍候', 'info');
    return;
  }
  try {
    store.set({ sidecar: await backend.sidecarInstall(), sidecarInstalling: true, sidecarProgress: null });
  } catch (error) {
    store.set({ error: `安装出站依赖失败：${errorText(error)}` });
  }
}

/** 依赖状态文案 → 按钮标签：装 / 升 / 修 各有各的动作词。 */
export function sidecarInstallLabel(state: SidecarStatus): string {
  switch (state.state) {
    case 'installed':
      return '重新安装';
    case 'needs-upgrade':
      return '升级依赖';
    case 'broken':
      return '修复依赖';
    default:
      return '安装依赖';
  }
}

/**
 * 点击事件的统一分发。
 *
 * 走 `data-action` 属性而不是给每个按钮单独挂监听：视图每次渲染都是整块换 innerHTML，
 * 逐按钮绑监听意味着每渲染一次就要重新绑一遍，漏绑一处就是「按钮没反应」。
 */
export async function dispatch(action: string, dataset: DOMStringMap): Promise<void> {
  switch (action) {
    case 'refresh':
      await refresh();
      return;

    // 两个默认值都是「写配置」的动作：走 run() 的全局门控与其它改配置的动作排队，
    // 返回值就是写盘之后的权威状态，直接写进 store —— 不必等收尾的整轮同步。
    case 'set-effort':
      await run(ACTION.setDefaults, async () => {
        store.set({ prefs: await backend.setDefaultEffort(dataset.effort ?? '') });
      });
      return;

    case 'set-context':
      await run(ACTION.setDefaults, async () => {
        store.set({ prefs: await backend.setContextWindow(Number(dataset.context ?? '')) });
      });
      return;

    case 'proxy-start': {
      const input = document.getElementById('port-input') as HTMLInputElement | null;
      const port = input ? Number.parseInt(input.value, 10) : Number.NaN;
      await run(ACTION.startProxy, async () => {
        if (Number.isFinite(port)) await backend.setPort(port);
        await backend.start(Number.isFinite(port) ? port : undefined);
      });
      return;
    }

    case 'proxy-stop':
      await run(ACTION.stopProxy, async () => {
        await backend.stop();
      });
      return;

    case 'refresh-token':
      // 后端把刷新后的 `ProxyStatus` 作为返回值送回来，直接写进 store：
      // invoke 一落地，界面上的到期时间就是新的，不用再打一轮 IPC 去重新读。
      // 凭据刷新不会改动 access / models，所以这一次跳过最终的整体同步。
      //
      // 但回话本身可能被 WebView2 的节流压住几十秒（实测复现过，见 raceWithEvent
      // 的注释与 kiro-debug.log 的分阶段计时），最小化时连事件也可能一起被压 ——
      // 所以三条通道赛跑，谁先到用谁：回话、`proxy://token-refreshed` 事件
      // （载荷就是同一份 ProxyStatus）、轮询（主动拉，见 pollForRefreshedStatus）。
      // 45 秒闸门只兜「三条全断」的底。
      //
      // `scoped`（见 ACTION_SCOPE）：它等的是最长 30 秒的上游 HTTP，只碰凭据文件、
      // 不改配置，因此不占用全局门控 —— 这 30 秒里用户想启动代理、复制地址、查额度都照常。
      await run(
        ACTION.refreshToken,
        async () => {
          const poll = pollForRefreshedStatus(store.get().status?.expiresAt ?? null);
          try {
            store.set({
              status: await raceWithEvent(
                backend.refreshToken(),
                'proxy://token-refreshed',
                poll.promise,
              ),
            });
          } finally {
            poll.cancel();
          }
          feedback.toast('凭据已刷新');
        },
        { resync: false },
      );
      return;

    case 'sync-models':
      await run(ACTION.syncModels, async () => {
        const models = await backend.syncModels();
        store.set({ models });
        feedback.toast(
          models.models.length ? `已同步 ${models.models.length} 个模型` : '上游没有返回模型',
          models.models.length ? 'info' : 'error',
        );
      });
      return;

    case 'copy':
      await copyToClipboard(dataset.kind as CopyKind);
      return;

    case 'copy-model':
      await copyModel(dataset.model ?? '');
      return;

    case 'copy-text': {
      const text = dataset.text ?? '';
      const label = dataset.label ?? '内容';
      if (!text) return;
      try {
        const copied = await backend.copyText(text);
        feedback.toast(copied ? `已复制${label}` : '没有可复制的内容', copied ? 'info' : 'error');
      } catch (error) {
        feedback.toast(errorText(error), 'error');
      }
      return;
    }

    case 'clear-model-filter':
      setModelFilter('');
      return;

    case 'usage':
      await queryUsage();
      return;

    case 'reset-key':
      await run(ACTION.resetKey, async () => {
        store.set({ access: await backend.resetKey() });
        feedback.toast('已生成新密钥，旧密钥立即失效');
      });
      return;

    case 'thirdparty-tab': {
      const tab = dataset.tab as ThirdPartyTab | undefined;
      if (tab) store.set({ thirdPartyTab: tab });
      // Trae 的模型配置在账号云端：每次切到它的页签都重扫一遍
      if (tab === 'trae') void loadTraeScan();
      return;
    }

    case 'workbuddy-toggle': {
      const model = dataset.model ?? '';
      if (!model) return;
      const state = store.get();
      // 勾选的基准是「扫描到的已接入集合」；第一次点卡片时把它物化成完整集合，
      // 之后焦点刷新重扫清单也不会覆盖未应用的改动。
      const importedIds = scanIds();
      const current = state.workbuddyChecked ?? importedIds;
      const next = current.includes(model)
        ? current.filter((item) => item !== model)
        : [...current, model];
      // 拨回与扫描一致时退回 null：应用按钮随之回到不可用，状态也不再「悬着」
      const same =
        next.length === importedIds.length && next.every((id) => importedIds.includes(id));
      store.set({ workbuddyChecked: same ? null : next });
      return;
    }

    case 'clear-workbuddy-filter':
      setWorkbuddyFilter('');
      return;

    case 'workbuddy-reset':
      // 恢复 = 丢掉未应用的勾选、回到扫描到的现状。纯本地状态重置，
      // 不走 run()：没有后端命令，也不该被别的动作的门控拦住。
      store.set({ workbuddyChecked: null });
      return;

    case 'workbuddy-apply': {
      const state = store.get();
      const checked = state.workbuddyChecked;
      if (!checked) return;
      // 没登记进 ACTION_SCOPE，按默认 `global` 处理：写 WorkBuddy 读的是同一份配置
      // （地址与密钥），和改配置的动作串行才不会拿到「改到一半」的值 ——
      // 与复制按钮的门控同理。收尾的 refresh() 会顺带重扫清单。
      const remove = scanIds().filter((id) => !checked.includes(id));
      await run(ACTION.workbuddyApply, async () => {
        // 写入的是全部勾选项而不是只写新增的：导入是合并式的（一致的条目「无变化」），
        // 密钥不一致的条目借此用当前密钥覆盖 —— 原先单独的「同步密钥」并进了这一步。
        const summary = checked.length ? await backend.workbuddyImport(checked) : null;
        let removed = 0;
        for (const model of remove) removed += await backend.workbuddyRemove(model);
        store.set({ workbuddyChecked: null });
        const parts = [
          summary?.added ? `新增 ${summary.added}` : '',
          summary?.updated ? `更新 ${summary.updated}` : '',
          removed ? `移除 ${removed}` : '',
        ].filter(Boolean);
        feedback.toast(
          parts.length ? `已同步 WorkBuddy：${parts.join('、')}` : 'WorkBuddy 已与勾选一致，没有变更',
        );
      });
      return;
    }

    case 'workbuddy-clear':
      // 与 workbuddy-apply 同理按默认 `global` 门控；收尾的 refresh() 会重扫清单。
      await run(ACTION.workbuddyClear, async () => {
        const removed = await backend.workbuddyClear();
        store.set({ workbuddyChecked: null });
        feedback.toast(
          removed ? `已清空 WorkBuddy：移除 ${removed} 个模型` : 'WorkBuddy 里没有指向本应用的条目',
          removed ? 'info' : 'error',
        );
      });
      return;

    case 'codex-toggle': {
      const model = dataset.model ?? '';
      if (!model) return;
      const current = store.get().codexChecked ?? codexCatalogIds();
      const next = current.includes(model)
        ? current.filter((item) => item !== model)
        : [...current, model];
      // 拨回与目录一致时退回 null —— 语义与 workbuddy-toggle 相同
      const imported = codexCatalogIds();
      const same =
        next.length === imported.length && next.every((id) => imported.includes(id));
      store.set({ codexChecked: same ? null : next });
      return;
    }

    case 'clear-codex-filter':
      setCodexFilter('');
      return;

    case 'codex-reset':
      // 恢复 = 丢掉未应用的勾选，回到目录现状。纯本地状态，不走 run()。
      store.set({ codexChecked: null });
      return;

    case 'codex-apply': {
      // 「应用」语义按勾选的出处分两路：
      // * 用户**明确**勾成空清单（codexChecked 已物化为 []）= 清空 —— 移除本应用
      //   的全部痕迹（provider、密钥与模型目录），与「清空」按钮同一出口；
      // * 没动过勾选、只是跟着目录现状（目录恰好为空 / 坏掉时 catalogIds 为空）
      //   走 import 修复 —— 那一下的意图是「重新接入」，顺手抹掉 provider 会吓到人。
      const explicit = store.get().codexChecked;
      if (explicit && explicit.length === 0) {
        await clearCodex();
        return;
      }
      const models = explicit ?? codexCatalogIds();
      // 与 WorkBuddy 同理按默认 `global` 门控：写的是同一份配置（地址与密钥），
      // 和改配置的动作串行才不会拿到「改到一半」的值。
      await run(ACTION.codexApply, async () => {
        const summary = await backend.codexImport(models);
        store.set({ codexChecked: null });
        const parts = [
          summary.configWritten ? 'provider 已写入' : '',
          summary.catalogWritten ? '模型目录已更新' : '',
          summary.modelWritten ? '默认模型已写入' : '',
          summary.keyWritten ? '密钥已同步' : '',
        ].filter(Boolean);
        feedback.toast(parts.length ? `已应用 Codex 变更：${parts.join('、')}` : 'Codex 已是最新配置，没有变更');
        // 确有写入才问重启：Codex 只在启动时读一次配置，跑着的不重启就不换模型；
        // 没在跑的不弹 —— 下次启动自然读新配置
        if (parts.length && summary.codexRunning) store.set({ codexRestartPrompt: 'applied' });
      });
      return;
    }

    case 'codex-remove':
      await clearCodex();
      return;

    case 'trae-toggle': {
      const model = dataset.model ?? '';
      if (!model) return;
      const current = store.get().traeChecked ?? traeIds();
      const next = current.includes(model)
        ? current.filter((item) => item !== model)
        : [...current, model];
      const imported = traeIds();
      const same = next.length === imported.length && next.every((id) => imported.includes(id));
      store.set({ traeChecked: same ? null : next });
      return;
    }

    case 'clear-trae-filter':
      setTraeFilter('');
      return;

    case 'trae-reset':
      store.set({ traeChecked: null });
      return;

    case 'trae-apply': {
      const checked = store.get().traeChecked;
      if (!checked) return;
      await run(ACTION.traeApply, async () => {
        const scan = await backend.traeApply(checked);
        store.set({ traeChecked: null, traeScan: scan });
        feedback.toast('Trae 已与勾选一致');
      });
      return;
    }

    case 'trae-remove':
      await run(ACTION.traeRemove, async () => {
        const before = traeIds().length;
        const scan = await backend.traeRemove();
        store.set({ traeChecked: null, traeScan: scan });
        feedback.toast(
          before ? `已取消 Trae 接入：移除 ${before} 个模型` : 'Trae 里没有指向本应用的模型',
          before ? 'info' : 'error',
        );
      });
      return;

    case 'codex-restart-confirm':
      // 先收弹窗再动手：无论重启成功与否都有 toast 收尾，弹窗不必等命令回来
      store.set({ codexRestartPrompt: null });
      await run(ACTION.codexRestart, async () => {
        const result = await backend.codexRestart();
        feedback.toast(
          result.restarted
            ? `已重启 ${result.app ?? 'Codex 应用'}，新配置在它启动时生效`
            : 'Codex 应用没有在运行，配置将在下次启动时生效',
        );
      });
      return;

    case 'codex-restart-dismiss':
      // 纯本地状态：关弹窗既没有后端命令，也不该闪一次忙碌态
      store.set({ codexRestartPrompt: null });
      return;

    case 'reveal':
      await reveal(dataset.path as RevealTarget);
      return;

    case 'sidecar-install':
      await startSidecarInstall();
      return;

    case 'quit':
      await backend.quit();
      return;

    case 'update-check':
      // 唯一入口是「应用更新」分区里的「重新检查」，点它的人本来就在这个分区里，
      // 检查结果直接由该分区就地呈现，不需要再导航一次。
      await updater.check(true);
      return;

    case 'update-install':
      await updater.install();
      return;

    case 'login-method': {
      const method = dataset.method as LoginMethod | undefined;
      if (method && !store.get().loginSession) {
        // 换方式就收起历史：Builder ID 没有域可填，留着浮层只会挡在说明文字上
        store.set({ loginMethod: method, loginSitesOpen: false });
      }
      return;
    }

    case 'login-sites-toggle':
      toggleLoginSites();
      return;

    case 'login-site-pick': {
      const { url, region } = dataset;
      if (url) pickLoginSite(url, region || store.get().loginRegion);
      return;
    }

    case 'login-start': {
      const { loginMethod, loginStartUrl, loginRegion } = store.get();
      await run(
        ACTION.login,
        async () => {
          const session = await backend.loginStart(
            loginMethod,
            loginMethod === 'idc' ? loginStartUrl : undefined,
            loginMethod === 'idc' ? loginRegion : undefined,
          );
          // 等待期间用户关了弹窗：这次登录已被 closeModal 取消，别再把会话写回去
          if (store.get().modal === 'login') store.set({ loginSession: session });
          else void backend.loginCancel();
        },
        { resync: false },
      );
      return;
    }

    case 'login-cancel':
      await backend.loginCancel();
      store.set({ loginSession: null });
      return;

    case 'login-reopen':
      try {
        await backend.loginReopen();
      } catch (error) {
        feedback.toast(errorText(error), 'error');
      }
      return;

    case 'account-select': {
      const id = dataset.id;
      if (id) await selectAccount(id);
      return;
    }

    case 'account-remove': {
      const id = dataset.id;
      if (id) await removeAccount(id);
      return;
    }

    case 'usage-mode': {
      const mode = dataset.mode;
      if (mode === 'single' || mode === 'sequential' || mode === 'credit') {
        await setUsageMode(mode);
      }
      return;
    }

    // ── 云池 ────────────────────────────────────────────────────────────
    case 'pool-upload':
      await uploadToPool();
      return;

    case 'pool-bind':
      await bindToPool();
      return;

    case 'pool-sync': {
      const uuid = dataset.uuid;
      if (uuid) await syncPoolNow(uuid);
      return;
    }

    case 'pool-unbind': {
      const uuid = dataset.uuid;
      if (uuid) await unbindPool(uuid, false);
      return;
    }

    case 'pool-delete': {
      const uuid = dataset.uuid;
      if (!uuid) return;
      if (store.get().poolConfirmDelete !== uuid) {
        store.set({ poolConfirmDelete: uuid });
        return;
      }
      await unbindPool(uuid, true);
      return;
    }

    case 'pool-goto-cloud': {
      const uuid = dataset.uuid;
      if (uuid) selectCloudPool(uuid);
      navigate('cloud');
      return;
    }

    case 'pool-delete-cancel':
      cancelPoolDelete();
      return;

    case 'pool-toggle-account': {
      const id = dataset.id;
      if (id) togglePoolUploadAccount(id);
      return;
    }

    case 'pool-contribute-toggle': {
      const uuid = dataset.uuid;
      const id = dataset.id;
      if (uuid && id) togglePoolContributeAccount(uuid, id);
      return;
    }

    case 'pool-contribute': {
      const uuid = dataset.uuid;
      if (uuid) await uploadToSlavePool(uuid);
      return;
    }

    // ── 云端管理（仅主设备） ────────────────────────────────────────────
    case 'cloud-select-pool': {
      const uuid = dataset.uuid;
      if (uuid) selectCloudPool(uuid);
      return;
    }

    case 'cloud-approve-device': {
      const id = dataset.id;
      if (id) await approveCloudDevice(id);
      return;
    }

    case 'cloud-remove-device': {
      const id = dataset.id;
      if (!id) return;
      if (store.get().cloudConfirmDeviceId !== id) {
        store.set({ cloudConfirmDeviceId: id, cloudConfirmItemId: null });
        return;
      }
      await removeCloudDevice(id);
      return;
    }

    case 'cloud-add-accounts':
      await addCloudAccounts();
      return;

    case 'cloud-toggle-account': {
      const id = dataset.id;
      if (id) toggleCloudAddAccount(id);
      return;
    }

    case 'cloud-remove-item': {
      const id = dataset.id;
      if (!id) return;
      if (store.get().cloudConfirmItemId !== id) {
        store.set({ cloudConfirmItemId: id, cloudConfirmDeviceId: null });
        return;
      }
      await removeCloudAccount(id);
      return;
    }

    case 'cloud-remove-cancel':
      cancelCloudRemove();
      return;

    case 'cloud-edit-remark': {
      const id = dataset.id;
      if (id) editCloudRemark(id);
      return;
    }

    case 'cloud-save-remark':
      await saveCloudRemark();
      return;

    case 'cloud-cancel-remark':
      cancelCloudRemark();
      return;

    case 'cloud-refresh':
      void loadPool().then(() => loadCloudDevices());
      return;

    case 'open-modal': {
      const modal = dataset.modal as ModalId | undefined;
      if (modal) openModal(modal);
      return;
    }

    case 'close-modal':
      closeModal();
      return;

    case 'goto': {
      const view = dataset.view as ViewId | undefined;
      if (view) navigate(view);
      return;
    }

    default:
      return;
  }
}

// ── 表单变更 ────────────────────────────────────────────────────────────

export async function savePort(raw: string): Promise<void> {
  const port = Number.parseInt(raw, 10);
  if (!Number.isFinite(port)) {
    feedback.toast('端口需为数字', 'error');
    await refresh();
    return;
  }
  await run(ACTION.savePort, async () => {
    await backend.setPort(port);
    feedback.toast(`端口已设置为 ${port}（下次启动生效）`);
  });
}

// ── 后端事件 ────────────────────────────────────────────────────────────

/**
 * 后端主动推送的事件。
 *
 * 由外壳在挂载时调用一次 —— 事件订阅是窗口级的，重复挂会越积越多，
 * 所以这里不做幂等保护，而是把「只调一次」的责任交给调用方（外壳只挂载一次）。
 * 收到事件后仍然只写 store：重画由订阅者完成，这里不需要知道界面长什么样。
 */
export async function bindBackendEvents(): Promise<void> {
  // 后台凭据刷新完成 / 自动启动完成时刷新界面，让到期时间与状态实时更新
  for (const name of ['proxy://token-refreshed', 'proxy://ready']) {
    await listen(name, () => {
      void refresh();
    });
  }
  // 设备码登录的结果（后台轮询线程发出）
  await listen<ProxyStatus>('login://done', (event) => {
    // 新登录 = 换了账号，额度也要跟着清空（模型由后端清缓存后重新推送）
    store.set({ status: event.payload, loginSession: null, modal: null, error: null, usage: null });
    feedback.toast('登录成功，凭据已保存');
    void refresh();
  });
  await listen<string>('login://failed', (event) => {
    store.set({ loginSession: null, error: `登录失败：${event.payload}` });
  });
  await listen<string>('proxy://token-refresh-failed', (event) => {
    store.set({ error: `凭据刷新失败：${event.payload}` });
  });

  // 账号保活轮次真的续上了某几个账号：只有正看着账号页时才重扫一遍，
  // 让「到期时间」自己变新。没停在账号页就不打扰（下次进入会重新拉）。
  await listen<number>('accounts://refreshed', () => {
    if (store.get().view === 'accounts') void loadAccounts();
  });

  // 云池后台同步完成（每 2 分钟一轮 / 手动同步）：更新云池状态；正看着云池 / 账号 / 云端管理
  // 页时重扫一遍账号清单，让云端账号与到期时间跟着变。主设备停在云端管理时顺手刷新设备状态
  // （待审批 / 刚被移除的从设备都在等它）。
  await listen<PoolStatus>('pool://synced', (event) => {
    applyPool(event.payload);
    const { view, cloudPoolUuid } = store.get();
    if (view === 'accounts' || view === 'pool' || view === 'cloud') void loadAccounts();
    if (view === 'cloud' && cloudPoolUuid) void loadCloudDevices();
  });

  // 每条新请求日志由后端推送：插到最前并保持 200 条上限（与后端缓冲一致）。
  await listen<RequestLogEntry>('log://request', (event) => {
    const next = [event.payload, ...store.get().requestLog].slice(0, 200);
    store.set({ requestLog: next });
  });

  // 缓存被后台刷新替换：直接把新值写进 store，不重新拉一遍。
  //
  // 这是「持久化 + 静默更新」的后半截：首屏的数字来自本地缓存，这个事件把它换成最新的。
  // 整条链路对用户是无感的 —— 没有加载态、没有闪烁，就是数字自己变了。
  await listen<ModelsState>('proxy://models-updated', (event) => {
    store.set({ models: event.payload });
  });
  await listen<UsageInfo>('proxy://usage-updated', (event) => {
    // 只换数值。后台刷新与「用户手动查一次」是两件事：手动那次有自己的 pending 记录，
    // 由它自己在收尾时出列 —— 这里顺手清掉别人的进行态，会让那颗按钮在查询还没回来时
    // 就先变回可点。
    store.set({ usage: event.payload });
  });

  // 出站依赖安装：进度 / 成功 / 失败（安装命令立即返回，结果全走事件）
  await listen<SidecarProgress>('sidecar://progress', (event) => {
    store.set({ sidecarProgress: event.payload });
  });
  await listen<SidecarStatus>('sidecar://done', (event) => {
    store.set({
      sidecar: event.payload,
      sidecarInstalling: false,
      sidecarProgress: null,
      error: null,
    });
    feedback.toast('出站依赖已安装，Claude 模型可用');
  });
  await listen<{ message: string }>('sidecar://failed', (event) => {
    store.set({ sidecarInstalling: false, sidecarProgress: null });
    // 提示停 6s：下载失败的原因值得多留一会儿
    store.set({ error: `出站依赖安装失败：${event.payload.message}` });
    void refresh();
  });
}
