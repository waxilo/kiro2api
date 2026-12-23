// 外壳组装与唯一的渲染循环。
//
// 这里是整个界面的「接线盒」，只做四件事：
//   1. 建一次静态外壳（标题栏 / 导航 / 内容区 / 弹窗宿主）—— 窗口按钮与滚动容器
//      的事件绑定不随内容重绘重建；
//   2. 订阅 store，任何状态变化都从这里出发重画；
//   3. 把点击 / 变更事件按委托分发给 `state/actions`；
//   4. 启动时按「先本地后联网」的顺序取数据。
//
// 关键约束：视图层是纯函数（状态进、HTML 出），所以**重画只有一个入口**。
// 旧实现里每个动作都自己调一次 `render()`，改动一处忘一处就会出现「数据变了界面没动」；
// 现在只要 `store.set` 了，界面必然会跟上。
import { applyPlatformClass } from '../../core/platform';
import { scheduler } from '../../services/scheduler';
import { updater } from '../../services/updater';
import {
  bindBackendEvents,
  closeLoginSites,
  closeModal,
  dispatch,
  navigate,
  refresh,
  reorderAccounts,
  savePort,
  setCloudRemarkInput,
  setCodexFilter,
  setLoginField,
  setModelFilter,
  setPoolBindUuid,
  setTraeFilter,
  setWorkbuddyFilter,
  useFeedback,
} from '../../state/actions';
import { store, type AppState, type ViewId } from '../../state/app-state';
import { esc } from '../../core/format';
import { bindEnglishFields } from '../shared/english-field';
import { captureFocus, restoreFocus } from '../shared/focus';
import { ScrollArea } from '../shared/scroll-area';
import { toast } from '../shared/toast';
import { renderModal } from '../modals';
import { VIEWS, type ViewSpec } from '../views';
import { codexRestartModal } from '../views/thirdparty';
import { renderRail, updateRail } from './rail';
import { bindTitlebar, renderTitlebar, reportShellReady, updateTitlebar } from './titlebar';

let headEl: HTMLElement;
let bodyEl: HTMLElement;
let modalEl: HTMLElement;
/** 导航 + 内容区。弹窗开着时整块 `inert`，见 `render()`。 */
let mainEl: HTMLElement;
let scrollArea: ScrollArea | null = null;
/**
 * 上一次渲染时挂的是哪个弹窗（`''` 表示没有）。
 *
 * 用途只有一个：判断「这一帧是不是刚打开」。弹窗的入场动画是 CSS 动画，节点一重建就会
 * 重播 —— 而 store 每变一次（在搜索框里敲一个字、后台推来一次模型清单）整个弹窗都会重建。
 * 结果是弹窗在用户打字时一次次轻微缩放，读起来就是「尺寸在变」。
 * 记住上次挂的是谁，只有换人时才让动画出场，其余帧一律加 `is-settled` 关掉。
 */
let lastModalKey = '';

// ── 组装 ────────────────────────────────────────────────────────────────

export function mountApp(container: HTMLElement): void {
  applyPlatformClass();

  // `data-tauri-drag-region="deep"` 会跳过按钮 / 输入框等可点击元素，
  // 所以标题栏里的按钮（更新入口与三个窗口按钮）照常可点，空白处抬手就能拖窗口。
  container.innerHTML = `
    <div class="titlebar" data-tauri-drag-region="deep">${renderTitlebar()}</div>
    <div class="shell-main">
      <aside class="rail">${renderRail()}</aside>
      <main class="content">
        <header class="view-head" id="view-head"></header>
        <div class="view-host">
          <div class="view-body" id="view-body"></div>
        </div>
      </main>
    </div>
    <div class="modal-host" id="modal-host"></div>
  `;

  const head = document.getElementById('view-head');
  const body = document.getElementById('view-body');
  const modal = document.getElementById('modal-host');
  const main = container.querySelector<HTMLElement>('.shell-main');
  if (!head || !body || !modal || !main) {
    throw new Error('外壳结构不完整：缺少 #view-head / #view-body / #modal-host / .shell-main');
  }
  headEl = head;
  bodyEl = body;
  modalEl = modal;
  mainEl = main;

  bindTitlebar();
  useFeedback({ toast });
  // 滚动容器在挂载时就固定下来，之后的每次重绘只换它的 innerHTML，
  // 因此自绘滚动条的观察者与指针事件不会被反复重建。
  scrollArea = new ScrollArea(bodyEl);
  bindEvents(container);

  store.subscribe((state, previous) => render(state, previous));
  render(store.get());

  // 顺序有讲究：外壳就绪先记一笔（后面任何一步炸掉，日志里都有这条分界线），
  // 再出本地状态（用户马上要看），最后才去联网检查更新 —— 它最慢，失败了也不该拖住首屏。
  reportShellReady();
  void boot();
}

async function boot(): Promise<void> {
  await refresh();
  await bindBackendEvents();
  await updater.init();
  // 全局后台 job：额度、凭据、更新在应用长期开着时的定期维护。
  // 放在启动刷新与 updater.init() 之后，三个计时器才与「刚推过的那一轮」对齐。
  scheduler.start();
  // 首屏若已有溢出内容，让滚动条自己亮一次，免得用户不知道下面还有东西
  scrollArea?.revealHint();
}

// ── 渲染 ────────────────────────────────────────────────────────────────

function render(state: AppState, previous?: AppState): void {
  // 三处常驻区域各自做定点更新：状态点、当前导航项、版本号这些每次都可能变，
  // 但它们所在的 DOM 结构不该被重建（会打断过渡动画、丢失文字选中）。
  updateTitlebar(state);
  updateRail(state);

  const spec = VIEWS[state.view];
  headEl.innerHTML = renderHead(spec, state);

  // 整块换 innerHTML 会丢焦点：端口输入框正在编辑时被后台事件触发一次重绘，
  // 光标就会跳走。先记下焦点与选区，换完再放回去。
  const focus = captureFocus(bodyEl);
  bodyEl.innerHTML = renderBody(spec, state);
  restoreFocus(bodyEl, focus);

  const switched = !previous || previous.view !== state.view;
  if (switched) {
    bodyEl.scrollTop = 0;
    playEnter(bodyEl);
  }
  scrollArea?.refresh();

  // 弹窗宿主在视图之外（fixed 定位不随内容滚动），但同走这一个渲染入口：
  // store 一变它就必然跟上，与「重画只有一个入口」的约束保持一致。
  //
  // 两种弹窗共用这一个宿主，优先级由「哪个更需要立刻回答」决定：Codex 重启确认是
  // 一个待决定的问句，它一旦挂出来就该盖住一切（它只在三方接入的操作之后出现，
  // 与概览弹窗本来也不会同时存在）。
  //
  // 弹窗里也有输入（模型搜索框），所以它同样要过一遍焦点快照 ——
  // 后台事件触发的重绘会把正在敲的字连同光标一起扔掉。
  const modalFocus = captureFocus(modalEl);
  // 弹窗开着时把导航与内容区整块 `inert`：遮罩只挡得住鼠标，Tab 键照样能跑到后面去，
  // 于是一个「盖住整页」的弹窗还允许用户按 Tab 点亮它下面的按钮。`inert` 一并解决
  // 聚焦、命中与读屏三件事。两个弹窗（确认弹窗与概览弹窗）都算「盖住了整页」。
  mainEl.inert = Boolean(state.modal || state.codexRestartPrompt);
  // 「刚打开」的判据：这一刻挂的弹窗与上一帧不是同一个。同一弹窗内的任何重绘都不再播动画。
  const modalKey = state.modal ?? (state.codexRestartPrompt ? 'codex-restart' : '');
  const modalOpened = modalKey !== lastModalKey;
  lastModalKey = modalKey;
  modalEl.innerHTML = codexRestartModal(state) || renderModal(state);
  if (modalKey && !modalOpened) {
    modalEl.querySelector('.modal-backdrop')?.classList.add('is-settled');
    modalEl.querySelector('.modal-card')?.classList.add('is-settled');
  }
  restoreFocus(modalEl, modalFocus);
  syncModalFocus(state, previous);

  // 放在最后：页面已经是正确的样子了，提示只是叠上去的一层，不参与布局。
  announceError(state, previous);
}

/**
 * 把「新的失败」播成一条浮层提示。
 *
 * 失败**不往页面里插东西**：一块顶部横幅会把内容整体推下去、把按钮挪位，
 * 而「刚才那件事失败了」并不是页面结构变了 —— 用户读到的是「页面抖了一下」。
 *
 * 由 store 的 `error` 字段统一驱动，而不是在每个失败点各调一次 `toast()`：
 * 后者漏一处就是「操作失败了，界面什么都没说」。事实上 `refresh()` 的失败与后端
 * `proxy://token-refresh-failed` 事件原本就只写 store、只靠横幅露面，
 * 收敛到这里之后它们也自动有了提示。
 *
 * `store.set` 只在值真的变了才通知，所以同一个错误连续写两次只会播一条 ——
 * 而 `run()` 在动作开始时会先把 `error` 清空，因此「重试又失败」照常提示。
 */
function announceError(state: AppState, previous?: AppState): void {
  if (!state.error || state.error === previous?.error) return;
  toast(state.error, 'error');
}

/**
 * 弹窗开 / 关那一帧的焦点搬家。
 *
 * * 打开：把焦点放进卡片（`tabindex="-1"`）。两件事因此成立 —— Escape 有接收者
 *   （键盘事件从焦点元素往上传），读屏也会念出 `aria-labelledby` 指的那颗标题。
 * * 关闭：还给原来那颗指标卡。用户关掉之后接着按 Tab 或回车，仍在熟悉的位置上。
 *
 * 只在「开 / 关」时搬家，不是每次重绘都抢焦点：后台事件每几秒就可能重画一次，
 * 每次都抢会把用户在别处的操作打断（例如刚点开下载源下拉框就被夺走焦点）。
 */
function syncModalFocus(state: AppState, previous?: AppState): void {
  if (state.modal && state.modal !== previous?.modal) {
    modalEl.querySelector<HTMLElement>('#modal-card')?.focus({ preventScroll: true });
    return;
  }
  if (!state.modal && previous?.modal) {
    document
      .querySelector<HTMLElement>(`[data-modal="${previous.modal}"]`)
      ?.focus({ preventScroll: true });
  }
}

function renderHead(spec: ViewSpec, state: AppState): string {
  const actions = spec.head(state);
  return `
    <div class="view-head-text">
      <h1 class="view-title">${esc(spec.title)}</h1>
      <p class="view-desc">${esc(spec.desc)}</p>
    </div>
    ${actions ? `<div class="view-head-actions">${actions}</div>` : ''}`;
}

function renderBody(spec: ViewSpec, state: AppState): string {
  // 这里只放视图自己的内容 —— 失败提示走浮层（见 `announceError`），
  // 页面结构不为「刚才失败了」这件事让位。
  return `<div class="view-stack">${spec.body(state)}</div>`;
}

/**
 * 切分区时让内容依次浮入。
 *
 * 只在「换页」时播一次，而不是每次刷新都播 —— 后台事件每几秒就可能重画一次，
 * 每次都做入场动画会变成持续的闪烁。所以这里必须主动摘掉类名，否则后续替换进来的
 * 子节点会连带重新播一遍。
 */
function playEnter(host: HTMLElement): void {
  host.classList.remove('is-entering');
  // 强制一次样式重算：同一帧内「删了又加」不会重启 CSS 动画
  void host.offsetWidth;
  host.classList.add('is-entering');
  window.setTimeout(() => host.classList.remove('is-entering'), 420);
}

// ── 事件 ────────────────────────────────────────────────────────────────

function bindEvents(container: HTMLElement): void {
  // 账号拖拽结束后浏览器会补发一次 click（落在原行 / 按钮上）：吞掉这一次，避免误触行内按钮。
  let suppressAccountClick = false;
  container.addEventListener('click', (event) => {
    if (suppressAccountClick) {
      suppressAccountClick = false;
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    const origin = event.target as HTMLElement | null;
    // 先看弹窗遮罩：点卡片外面就是「关掉」，这是浮层的通用直觉。
    // 判据写成「命中了 data-modal-dismiss，且点到的不是卡片内部」——
    // 比给卡片挂 stopPropagation 稳，视图整块换 innerHTML 也不会失效。
    const dismiss = origin?.closest<HTMLElement>('[data-modal-dismiss]');
    if (dismiss && !origin?.closest('.modal-card')) {
      closeModal();
      return;
    }
    // 再看导航：它与动作按钮可能嵌套在同一块结构里，先匹配更具体的语义
    const nav = origin?.closest<HTMLElement>('[data-nav]');
    if (nav?.dataset.nav) {
      navigate(nav.dataset.nav as ViewId);
      return;
    }
    const action = origin?.closest<HTMLElement>('[data-action]');
    if (action) {
      void dispatch(action.dataset.action ?? '', action.dataset);
      return;
    }
    // 点在下拉浮层外面就收起它 —— 浮层菜单的通用直觉。点输入框本身不收起
    // （光标落进去是想接着改字，不是「不要这个菜单了」）。
    if (!origin?.closest('#login-sites')) closeLoginSites();
  });

  // 登录弹窗的两个输入框逐键进 store（纯内存，不写盘）：弹窗会被后台事件重绘，
  // 值只存在 DOM 里的话，没点「登录」之前敲的字会被换掉。
  container.addEventListener('input', (event) => {
    const target = event.target as HTMLInputElement;
    if (target.id === 'login-start-url') setLoginField('startUrl', target.value);
    else if (target.id === 'login-region') setLoginField('region', target.value);
    else if (target.id === 'pool-bind-uuid') setPoolBindUuid(target.value);
    else if (target.id === 'cloud-remark-input') setCloudRemarkInput(target.value);
  });

  // 用 change 而不是 input：输入端口时不要每敲一个字符就写盘 + 重绘
  container.addEventListener('change', (event) => {
    const target = event.target as HTMLElement;
    switch (target.id) {
      case 'port-input':
        void savePort((target as HTMLInputElement).value);
        return;
      case 'update-source-input':
        void updater.setSource((target as HTMLSelectElement).value);
        return;
      case 'auto-update-input':
        void updater.setAutoUpdate((target as HTMLInputElement).checked);
        return;
      default:
        return;
    }
  });

  // 三个搜索框（可用模型弹窗、三方接入分区的两张网格）按 id 分流，各自的值归各自的动作。
  bindEnglishFields(container, (id, next) => {
    if (id === 'workbuddy-filter') setWorkbuddyFilter(next);
    else if (id === 'codex-filter') setCodexFilter(next);
    else if (id === 'trae-filter') setTraeFilter(next);
    else setModelFilter(next);
  });

  // Escape 关弹窗；没有弹窗时清空搜索。焦点还在框里，重绘后外壳的焦点快照会把光标放回原位。
  //
  // 顺序有讲究：弹窗浮在最上面一层，用户按 Escape 想的一定是「关掉这个」，
  // 而不是「清空下面那个搜索框」。
  container.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape') return;
    // 历史下拉浮在弹窗内容之上：Esc 先收它，再退到「关弹窗」——
    // 用户按 Esc 想的是「收起这层」，不是「连登录一起放弃」。
    if (store.get().loginSitesOpen) {
      closeLoginSites();
      return;
    }
    if (store.get().modal) {
      closeModal();
      return;
    }
    const target = event.target as HTMLElement;
    if (target.id === 'model-filter' && store.get().modelFilter) setModelFilter('');
    if (target.id === 'workbuddy-filter' && store.get().workbuddyFilter) {
      setWorkbuddyFilter('');
    }
    if (target.id === 'codex-filter' && store.get().codexFilter) {
      setCodexFilter('');
    }
  });

  // 账号行拖拽排序（只有顺序轮询模式会渲染带 `data-account-ids` 的账号行）。
  //
  // 用 pointer 事件自己实现，不走 HTML5 拖放：Tauri 窗口默认接管原生 drag-drop，
  // WebView 里的 HTML5 拖放事件会被吞掉，拖不动。落点按目标行垂直中线判定插到前 / 后；
  // 同一账号的多个来源合并成一行，拖拽时整组（`data-account-ids`）一起移动。
  const DRAG_THRESHOLD = 4;
  let dragState: {
    id: string;
    pointerId: number;
    startY: number;
    active: boolean;
    row: HTMLElement;
  } | null = null;
  let dropTarget: { id: string; after: boolean } | null = null;
  const clearDropMark = (): void => {
    container
      .querySelectorAll('.account-row.is-drop-before, .account-row.is-drop-after')
      .forEach((row) => row.classList.remove('is-drop-before', 'is-drop-after'));
  };
  const resetDragState = (): void => {
    if (dragState?.active) dragState.row.classList.remove('is-dragging');
    dragState = null;
    dropTarget = null;
    clearDropMark();
  };
  const dragRowFrom = (target: EventTarget | null): HTMLElement | null =>
    (target as HTMLElement | null)?.closest<HTMLElement>('.account-row[data-account-ids]') ?? null;

  container.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) return;
    // 行内按钮 / 输入控件上的按下不启动拖拽
    if ((event.target as HTMLElement | null)?.closest('button, a, input, select')) return;
    const row = dragRowFrom(event.target);
    if (!row?.dataset.accountId) return;
    dragState = {
      id: row.dataset.accountId,
      pointerId: event.pointerId,
      startY: event.clientY,
      active: false,
      row,
    };
    dropTarget = null;
  });

  // move / up 挂在 document 上：指针拖出内容区或行被重绘替换时也能收到收尾事件。
  document.addEventListener('pointermove', (event) => {
    const state = dragState;
    if (!state || event.pointerId !== state.pointerId) return;
    if (!state.active) {
      if (Math.abs(event.clientY - state.startY) < DRAG_THRESHOLD) return;
      state.active = true;
      state.row.classList.add('is-dragging');
    }
    event.preventDefault();
    const over = dragRowFrom(document.elementFromPoint(event.clientX, event.clientY));
    if (!over?.dataset.accountId || over.dataset.accountId === state.id) {
      clearDropMark();
      dropTarget = null;
      return;
    }
    const rect = over.getBoundingClientRect();
    const after = event.clientY > rect.top + rect.height / 2;
    clearDropMark();
    over.classList.add(after ? 'is-drop-after' : 'is-drop-before');
    dropTarget = { id: over.dataset.accountId, after };
  });

  document.addEventListener('pointerup', (event) => {
    const state = dragState;
    if (!state || event.pointerId !== state.pointerId) return;
    const target = dropTarget;
    const active = state.active;
    const moving = state.id;
    resetDragState();
    if (!active) return;
    suppressAccountClick = true;
    window.setTimeout(() => {
      suppressAccountClick = false;
    }, 0);
    if (!target || target.id === moving) return;
    // 同一账号的多个来源合并成一行：拖拽时整组（组内全部 id）一起移动。
    const rows = Array.from(
      container.querySelectorAll<HTMLElement>('.account-row[data-account-ids]'),
    ).map((row) => ({
      id: row.dataset.accountId ?? '',
      ids: (row.dataset.accountIds ?? row.dataset.accountId ?? '')
        .split(',')
        .filter(Boolean),
    }));
    const from = rows.findIndex((group) => group.id === moving);
    if (from < 0) return;
    const [movingGroup] = rows.splice(from, 1);
    const targetIndex = rows.findIndex((group) => group.id === target.id);
    if (targetIndex < 0) return;
    rows.splice(target.after ? targetIndex + 1 : targetIndex, 0, movingGroup);
    void reorderAccounts(rows.flatMap((group) => group.ids));
  });

  document.addEventListener('pointercancel', () => resetDragState());

  // 窗口重新可见 / 重新获得焦点时补一次状态同步。
  //
  // WebView2 在窗口最小化 / 被遮挡时会被 Chromium 节流，任务投递（后端命令的响应、
  // 后端推来的事件）都会延后。实测出现过「后端早就把新凭据写好并 emit 了事件，
  // 界面还停在旧的到期时间」，而动作的进行态也就一直不解除。回到可见状态时补一次即可，
  // 代价是四个本地 IPC（不发网络请求）。
  //
  // `focus` 那一条另有一个场景：应用窗口一直开着，用户去窗口外面执行了 `kiro-cli login`，
  // 回到窗口就该看见凭据已经就绪。这原本是概览页那颗「刷新」按钮唯一独占的事 ——
  // 现在由它自己完成，那颗按钮就不再需要了。
  //
  // 唯一例外：光标正停在某个输入控件里时不重画（见 `isEditing`）。
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') void syncOnRegain();
  });
  window.addEventListener('focus', () => void syncOnRegain());
}

/**
 * 焦点回到本窗口时的那次同步。
 *
 * 用户正把光标放在某个输入控件里（端口、自启动开关、模型搜索框、下载源下拉框）时跳过：
 * 重绘是整块换 innerHTML，没提交的输入会回到上一次的状态 —— 而「读一遍本地状态」这件事
 * 晚一秒没有任何代价，用户正在敲的字却会白敲。
 */
function syncOnRegain(): Promise<void> {
  return isEditing() ? Promise.resolve() : refresh();
}

/** 焦点是不是落在某个输入控件里（原生输入框 / 下拉框 / 自绘搜索框）。 */
function isEditing(): boolean {
  const active = document.activeElement;
  if (!(active instanceof HTMLElement)) return false;
  return (
    active instanceof HTMLInputElement ||
    active instanceof HTMLSelectElement ||
    active.matches('[role="textbox"]')
  );
}
