// 三方接入：管理第三方客户端里「指向本应用」的自定义模型。
//
// 这一页只认地址与端口都指向本代理的条目（host+端口匹配在 Rust 侧完成）：
// WorkBuddy 里配给别的服务的模型一概不出现 —— 看不见，也就删不到。
// 扫描在进入分区、焦点回到窗口和每次动作收尾时各刷一次，纯本地读盘，没有加载态可言。
//
// tab 条按浏览器页签的形制设计（在上的横条、激活项与内容区相连），
// 每个客户端一个页签，加新客户端只多一个 tab，不动布局。
//
// 模型区是一张可多选的卡片网格，勾选状态直接表达「在不在客户端里」：
// WorkBuddy 勾的是自定义模型清单，Codex 勾的是 /model 选择器的目录文件
// （kiro2api-model-catalog.json）。勾选都不立即写盘 —— 攒到点「应用」
// 一次性落地：批量操作少等多次写盘，误点也可以「恢复」反悔。
import { esc } from '../../core/format';
import { ACTION } from '../../state/actions';
import { type AppState, type ThirdPartyTab } from '../../state/app-state';
import { renderEnglishField } from '../shared/english-field';
import { actionAttrs, emptyState, note, rateLabel, statusPill, tonePill } from '../shared/render';
import type { ViewSpec } from './types';

interface TabSpec {
  id: ThirdPartyTab;
  label: string;
}

const TABS: TabSpec[] = [
  { id: 'workbuddy', label: 'WorkBuddy' },
  { id: 'codex', label: 'Codex' },
  { id: 'trae', label: 'Trae' },
];

/**
 * 可接入 Codex 的模型：除 `auto` 外都行。
 *
 * 家族不是筛子 —— Codex 的 /model 只认目录里的 slug，目录条目自带能力声明，
 * Claude / DeepSeek / GLM 一样能被选中并正常发请求。`auto` 是 Kiro 的「自选模型」
 * 占位，能力无从声明，与 Rust 侧 `clean_models` 同一规则。
 */
const isSelectableModel = (id: string) => id.trim() !== 'auto';

export const thirdpartyView: ViewSpec = {
  id: 'thirdparty',
  label: '三方接入',
  title: '三方接入',
  desc: '管理第三方客户端里指向本应用的自定义模型；只认地址与端口都匹配的条目',

  head: () => '',

  body: (state) =>
    `${tabBar(state)}${
      state.thirdPartyTab === 'workbuddy'
        ? workbuddyPanel(state)
        : state.thirdPartyTab === 'codex'
          ? codexPanel(state)
          : traePanel(state)
    }`,
};

function tabBar(state: AppState): string {
  return `
    <div class="tabs" role="tablist" aria-label="第三方客户端">
      ${TABS.map((tab) => {
        const active = tab.id === state.thirdPartyTab;
        return (
          `<button class="tab${active ? ' is-active' : ''}" role="tab"` +
          ` aria-selected="${active}" type="button"` +
          ` data-action="thirdparty-tab" data-tab="${tab.id}">${esc(tab.label)}</button>`
        );
      }).join('')}
    </div>`;
}

function workbuddyPanel(state: AppState): string {
  const scan = state.workbuddyScan;
  if (!scan) {
    return `<div class="card">${emptyState('正在读取 WorkBuddy 清单')}</div>`;
  }
  if (!scan.installed) {
    return note(
      '未找到 WorkBuddy（<code>~/.workbuddy</code> 不存在）。请确认 WorkBuddy 已安装并启动过一次，再回到这里管理。',
    );
  }
  const scanError = scan.error ? note(esc(scan.error), 'warn') : '';
  return `${scanError}${modelsCard(state)}`;
}

/**
 * Codex 面板：与 WorkBuddy 同一张卡形 —— 卡头（标题 · 计数 · 恢复 · 取消接入 ·
 * 应用），下面依次是搜索框、网格、说明行。
 *
 * 差异只在语义：WorkBuddy 勾的是自定义模型清单，Codex 勾的是 /model 选择器的
 * 目录文件（kiro2api-model-catalog.json）。provider 的异常状态（密钥不一致、
 * 已配置未激活）不进卡头 —— 用与扫描错误同款的警示条就地说明，健康态不占地方；
 * 目录指针被别家接管时网格退化成一句说明 —— 本应用不碰别家的目录。
 */
function codexPanel(state: AppState): string {
  const scan = state.codexScan;
  if (!scan) {
    return `<div class="card">${emptyState('正在读取 Codex 配置')}</div>`;
  }
  if (!scan.installed) {
    return note(
      '未找到 Codex（<code>~/.codex</code> 不存在）。请确认 Codex CLI 已安装并运行过一次，再回到这里管理。',
    );
  }
  const scanError = scan.error ? note(esc(scan.error), 'warn') : '';
  return `${scanError}${codexStateNote(state)}${codexCard(state)}`;
}

/** provider 的两种异常状态：与扫描错误同一条警示条通道，健康态不占地方。 */
function codexStateNote(state: AppState): string {
  const scan = state.codexScan;
  if (!scan || !scan.entries.length) return '';
  if (!scan.entries.every((entry) => entry.keyMatches)) {
    return note(
      '配置里记录的密钥与当前代理密钥不一致（多半是重置过密钥），Codex 的请求会被 401 拒绝；点「应用」用当前密钥覆盖。',
      'warn',
    );
  }
  if (!scan.entries.some((entry) => entry.active)) {
    return note(
      'provider 已写入但 Codex 没在用它（顶层 model_provider 指向别家）；点「应用」切到本应用。',
      'warn',
    );
  }
  return '';
}

function codexCard(state: AppState): string {
  const scan = state.codexScan;
  if (!scan) return '';
  const entries = scan.entries;
  const imported = entries.length > 0;
  // 单供应商正常只有一条；多条按最坏情况算密钥状态，与 WorkBuddy 面板同一口径
  const keyOk = entries.every((entry) => entry.keyMatches);
  const active = imported && entries.some((entry) => entry.active);
  const foreign = scan.catalogState === 'foreign';
  const catalogIds = scan.catalogState === 'ours' ? scan.catalogModels : [];
  const catalogSet = new Set(catalogIds);
  const rates = state.models?.rates ?? {};

  // 任意家族的模型都能进目录（档位按模型自己的能力声明）；目录里已有的条目
  // 就算已从模型清单移除也仍占一张卡 —— 看得见才删得掉
  const available = (state.models?.models ?? []).filter(isSelectableModel);
  const availableSet = new Set(available);
  const universe = [...new Set([...available, ...catalogIds])];
  const raw = state.codexFilter;
  const query = raw.trim();
  const needle = query.toLowerCase();
  const shown = needle ? universe.filter((id) => id.toLowerCase().includes(needle)) : universe;
  const checked = new Set(state.codexChecked ?? catalogIds);
  const dirty =
    [...checked].some((id) => !catalogSet.has(id)) || catalogIds.some((id) => !checked.has(id));
  // Codex /model 里用户当前的选择（目录是我们的才上报），并入计数一行
  const current = scan.catalogState === 'ours' ? scan.activeModel : null;

  // 还没有模型清单：与 WorkBuddy 同款 —— 只有标题的卡头 + 引导去同步；
  // 清单里有模型但全被筛掉（只剩 auto）时，说明是过滤后为空而不是没同步过
  if (!universe.length) {
    const hasModels = (state.models?.models ?? []).length > 0;
    return `
      <div class="card">
        <div class="card-head"><span class="card-title">Codex 模型</span></div>
        ${emptyState(
          hasModels ? '清单里没有可接入的模型' : '还没有可用模型清单',
          hasModels
            ? 'auto 是 Kiro 的自选模型占位，没有确定能力，不能写进 Codex 目录'
            : '先到概览页「可用模型」弹窗同步',
        )}
      </div>`;
  }

  const clear = raw
    ? `<button class="filter-clear" type="button" data-action="clear-codex-filter"` +
      ` data-refocus="codex-filter" aria-label="清空搜索" title="清空搜索">×</button>`
    : '';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">Codex 模型</span>
        <span class="card-head-spacer"></span>
        ${countChip(countLabel(universe.length, shown.length, query, catalogIds.length, current))}
        <button class="small" type="button" data-action="codex-reset"` +
        `${dirty ? '' : ' disabled'} title="放弃未应用的勾选，恢复当前配置">恢复</button>
        <button class="small" type="button" data-action="codex-remove"` +
        `${imported ? ` title="还原接管前的 Codex 配置，并移除指向本应用的条目"${actionAttrs(state, ACTION.codexRemove)}` : ' disabled'}>取消接入</button>
        <button class="small primary" type="button" data-action="codex-apply"` +
        `${!dirty && (checked.size === 0 || (imported && keyOk && active)) ? ' disabled' : ''}` +
        `${!dirty && checked.size === 0 ? ' title="先勾选要接入的模型"' : ''}${actionAttrs(state, ACTION.codexApply)}>应用</button>
      </div>
      ${foreign
        ? note(
            '模型目录由其他工具接管（<code>model_catalog_json</code> 指向别的文件），本应用不会改动它；如需在这里挑选模型，先在 Codex 配置里移除那条指针。',
            'warn',
          )
        : `
      <div class="filter-bar">
        ${renderEnglishField({
          id: 'codex-filter',
          value: raw,
          placeholder: '搜索模型名',
          className: 'filter-input',
        })}
        ${clear}
      </div>
      <div class="model-card-list">
        ${shown.length
          ? shown.map((model) =>
              codexModelCard(model, checked.has(model), availableSet.has(model), rates[model]),
            ).join('')
          : `<div class="model-card-empty">没有匹配「${esc(query)}」的模型，换个关键词试试</div>`}
      </div>`}
      <div class="wb-hint">勾选写入 Codex 的模型目录（kiro2api-model-catalog.json），点「应用」一次生效；任意家族的模型都能接入（gpt / claude / deepseek…），推理档位按模型自己的能力声明，不收 effort 的模型不显示档位；「取消接入」把 config.toml 还原成接管前的样子并移除指向本应用的条目；「恢复」放弃未应用的改动。Codex 只在启动时读一次配置，应用之后要重启才认得新目录</div>
    </div>`;
  }

/** 一张模型卡：整卡一颗按钮，选中就是整卡的主色描边 + 底色（与 WorkBuddy 同款）。
 *  目录里有、可选清单里没有的条目单独说明 —— 多半是模型从清单移除后的残留。 */
function codexModelCard(model: string, checked: boolean, known: boolean, rate: number | undefined): string {
  const pill = checked && !known ? tonePill('off', '不在模型列表') : '';
  return (
    `<button class="model-card${checked ? ' is-checked' : ''}" type="button"` +
    ` data-action="codex-toggle" data-model="${esc(model)}"` +
    ` aria-pressed="${checked}">` +
    `<span class="model-card-name" title="${esc(model)}">${esc(model)}</span>` +
    rateLabel(rate) +
    pill +
    `</button>`
  );
}

/**
 * 模型卡片网格：可用模型 ∪ 已接入条目，一张卡一个模型，勾选即「在不在 WorkBuddy 里」。
 *
 * 已接入但不在可用模型清单里的条目也占一张卡（标「不在模型列表」）—— 多半是模型从
 * 清单移除后的残留，看得见才删得掉。
 */
function modelsCard(state: AppState): string {
  const entries = state.workbuddyScan?.entries ?? [];
  const importedIds = [...new Set(entries.map((entry) => entry.id))];
  const importedSet = new Set(importedIds);
  // 同一 id 有多条时按最坏情况算：有一条密钥不一致就按不一致提示
  const keyOk = new Map<string, boolean>();
  for (const entry of entries) {
    keyOk.set(entry.id, (keyOk.get(entry.id) ?? true) && entry.keyMatches);
  }
  const available = state.models?.models ?? [];
  const availableSet = new Set(available);
  const universe = [...new Set([...available, ...importedIds])];

  if (!universe.length) {
    return `
      <div class="card">
        <div class="card-head"><span class="card-title">WorkBuddy 模型</span></div>
        ${emptyState('还没有可用模型清单', '先到概览页「可用模型」弹窗同步')}
      </div>`;
  }

  const raw = state.workbuddyFilter;
  const query = raw.trim();
  const needle = query.toLowerCase();
  const shown = needle ? universe.filter((id) => id.toLowerCase().includes(needle)) : universe;

  const checked = new Set(state.workbuddyChecked ?? importedIds);
  const dirty =
    [...checked].some((id) => !importedSet.has(id)) ||
    importedIds.some((id) => !checked.has(id));
  const clear = raw
    ? `<button class="filter-clear" type="button" data-action="clear-workbuddy-filter"` +
      ` data-refocus="workbuddy-filter" aria-label="清空搜索" title="清空搜索">×</button>`
    : '';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">WorkBuddy 模型</span>
        <span class="card-head-spacer"></span>
        ${countChip(countLabel(universe.length, shown.length, query, importedIds.length))}
        <button class="small" type="button" data-action="workbuddy-reset"` +
        `${dirty ? '' : ' disabled'} title="放弃未应用的勾选，恢复当前配置">恢复</button>
        <button class="small" type="button" data-action="workbuddy-clear"` +
        `${importedIds.length ? actionAttrs(state, ACTION.workbuddyClear) : ' disabled'}>清空</button>
        <button class="small primary" type="button" data-action="workbuddy-apply"` +
        `${dirty ? '' : ' disabled'}${actionAttrs(state, ACTION.workbuddyApply)}>应用</button>
      </div>
      <div class="filter-bar">
        ${renderEnglishField({
          id: 'workbuddy-filter',
          value: raw,
          placeholder: '搜索模型名',
          className: 'filter-input',
        })}
        ${clear}
      </div>
      <div class="model-card-list">
        ${cardGrid(shown, checked, keyOk, availableSet, query, state.models?.rates ?? {})}
      </div>
      <div class="wb-hint">勾选写入、取消勾选移除，点「应用」一次生效；「清空」一次移除全部指向本应用的条目，取消全部勾选再「应用」效果相同；「恢复」放弃未应用的改动。写入使用当前代理地址与密钥，并开启工具调用 / 图片输入 / 思考模式；WorkBuddy 侧已有条目一并同步这三项，其余设置不动</div>
    </div>`;
}

function cardGrid(
  shown: string[],
  checked: Set<string>,
  keyOk: Map<string, boolean>,
  availableSet: Set<string>,
  query: string,
  rates: Record<string, number>,
): string {
  if (!shown.length) {
    return `<div class="model-card-empty">没有匹配「${esc(query)}」的模型，换个关键词试试</div>`;
  }
  return shown
    .map((model) =>
      modelCard(model, checked.has(model), keyOk.get(model) ?? true, availableSet.has(model), rates[model]),
    )
    .join('');
}

/** 一张模型卡：整卡一颗按钮，选中就是整卡的主色描边 + 底色，不再画勾选框。 */
function modelCard(model: string, checked: boolean, keyOk: boolean, known: boolean, rate: number | undefined): string {
  // 徽标只挑最要紧的一件事说：密钥不一致是接线错误，优先于「不在模型列表」的提醒
  const pill = !checked
    ? ''
    : !keyOk
      ? statusPill({ tone: 'warn', label: '密钥不一致', detail: '' })
      : known
        ? ''
        : tonePill('off', '不在模型列表');
  return (
    `<button class="model-card${checked ? ' is-checked' : ''}" type="button"` +
    ` data-action="workbuddy-toggle" data-model="${esc(model)}"` +
    ` aria-pressed="${checked}">` +
    `<span class="model-card-name" title="${esc(model)}">${esc(model)}</span>` +
    rateLabel(rate) +
    pill +
    `</button>`
  );
}

/**
 * 卡头的计数块。
 *
 * 定宽（`.card-sub.count`）+ 右对齐：内容里含「当前 <模型名>」，长短随模型名变化，
 * 而它右边紧跟着「恢复 / 取消接入 / 应用」三颗按钮 —— 不定宽的话，切页签或改搜索词时
 * 这三颗按钮会整体左右横移。完整内容写在 `title` 里，放不下时省略号收尾。
 *
 * 顺手转义：模型名来自上游清单与本地配置文件，不保证只有字母数字。
 */
function countChip(label: string): string {
  return `<span class="card-sub count" title="${esc(label)}">${esc(label)}</span>`;
}

/**
 * 卡头的计数：没搜索时是总数，搜索时是「命中 / 总数」；两种都带上已接入数。
 * Codex 的目录是我们的才带上 Codex 当前选中的模型（与 WorkBuddy 共用，多传这一个参数）。
 */
function countLabel(
  total: number,
  matched: number,
  query: string,
  imported: number,
  current?: string | null,
): string {
  const base = query ? `${matched} / ${total}` : `共 ${total} 个`;
  const withImported = `${base} · 已接入 ${imported}`;
  return current ? `${withImported} · 当前 ${current}` : withImported;
}

/**
 * Trae 面板：Trae 的自定义模型是账号云端配置，由本应用带 Trae 登录态调云端接口管理
 * （见 Rust 侧 `trae.rs`）。扫描结果是「指向本应用（密钥匹配）」的条目，勾选即
 * 「在不在 Trae 里」，点「应用」后缺的添加、地址/密钥不同的更新、取消勾选的删除。
 * 未安装 / 未登录 / 接口失败时给出提示，并保留手动复制配置兜底。
 */
function traePanel(state: AppState): string {
  const scan = state.traeScan;
  if (!scan) {
    return `<div class="card">${emptyState('正在读取 Trae 配置')}</div>`;
  }
  if (!scan.installed) {
    return `${note(
      '未找到 Trae（Trae CN / Trae 国际版）。请确认已安装并登录 Trae，切回本页签重试；也可以用手动配置。',
    )}${traeManualCard(state)}`;
  }
  if (!scan.loggedIn) {
    return `${note(esc(scan.error ?? '请先打开并登录 Trae，再切回本页签重试。'))}${traeManualCard(state)}`;
  }
  if (scan.error) {
    return `${note(esc(scan.error), 'warn')}${traeManualCard(state)}`;
  }
  return traeCard(state);
}

function traeCard(state: AppState): string {
  const scan = state.traeScan;
  if (!scan) return '';
  const importedIds = [...new Set(scan.entries.map((entry) => entry.model))];
  const importedSet = new Set(importedIds);
  const rates = state.models?.rates ?? {};
  const available = (state.models?.models ?? []).filter(isSelectableModel);
  const availableSet = new Set(available);
  const universe = [...new Set([...available, ...importedIds])];

  if (!universe.length) {
    return `
      <div class="card">
        <div class="card-head"><span class="card-title">Trae 模型</span></div>
        ${emptyState('还没有可用模型清单', '先到概览页「可用模型」弹窗同步')}
      </div>`;
  }

  const raw = state.traeFilter;
  const query = raw.trim();
  const needle = query.toLowerCase();
  const shown = needle ? universe.filter((id) => id.toLowerCase().includes(needle)) : universe;
  const checked = new Set(state.traeChecked ?? importedIds);
  const dirty =
    [...checked].some((id) => !importedSet.has(id)) || importedIds.some((id) => !checked.has(id));
  const clear = raw
    ? `<button class="filter-clear" type="button" data-action="clear-trae-filter"` +
      ` data-refocus="trae-filter" aria-label="清空搜索" title="清空搜索">×</button>`
    : '';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">Trae 模型</span>
        <span class="card-head-spacer"></span>
        ${countChip(countLabel(universe.length, shown.length, query, importedIds.length))}
        <button class="small" type="button" data-action="trae-reset"` +
        `${dirty ? '' : ' disabled'} title="放弃未应用的勾选，恢复当前配置">恢复</button>
        <button class="small" type="button" data-action="trae-remove"` +
        `${importedIds.length ? actionAttrs(state, ACTION.traeRemove) : ' disabled'}>取消接入</button>
        <button class="small primary" type="button" data-action="trae-apply"` +
        `${dirty ? actionAttrs(state, ACTION.traeApply) : ' disabled'}>应用</button>
      </div>
      <div class="filter-bar">
        ${renderEnglishField({
          id: 'trae-filter',
          value: raw,
          placeholder: '搜索模型名',
          className: 'filter-input',
        })}
        ${clear}
      </div>
      <div class="model-card-list">
        ${
          shown.length
            ? shown
                .map((model) =>
                  traeCardItem(
                    model,
                    checked.has(model),
                    availableSet.has(model),
                    rates[model],
                  ),
                )
                .join('')
            : `<div class="model-card-empty">没有匹配「${esc(query)}」的模型，换个关键词试试</div>`
        }
      </div>
      <div class="wb-hint">勾选写入 Trae 的自定义模型，取消勾选移除，点「应用」一次生效；写入使用当前代理地址与密钥（API 格式 OpenAI Chat Completions）。Trae 的模型配置存在账号云端，同一账号换设备登录也能看到；本应用代理需在运行中（Trae 添加时会校验连通性）。Trae 模型接口非官方，升级后若失效请用手动配置。</div>
    </div>`;
}

/** Trae 模型卡：整卡一颗按钮，勾选即「在 Trae 里」。 */
function traeCardItem(
  model: string,
  checked: boolean,
  known: boolean,
  rate: number | undefined,
): string {
  const pill = checked && !known ? tonePill('off', '不在模型列表') : '';
  return (
    `<button class="model-card${checked ? ' is-checked' : ''}" type="button"` +
    ` data-action="trae-toggle" data-model="${esc(model)}"` +
    ` aria-pressed="${checked}">` +
    `<span class="model-card-name" title="${esc(model)}">${esc(model)}</span>` +
    rateLabel(rate) +
    pill +
    `</button>`
  );
}

/** 手动配置兜底：未安装 / 未登录 / 云端接口失败时给可复制的地址、密钥与模型清单。 */
function traeManualCard(state: AppState): string {
  const access = state.access;
  const base = (access?.openaiBaseUrl ?? '').replace(/\/+$/, '');
  const endpoint = base ? `${base}/chat/completions` : '';
  const hasKey = Boolean(access?.hasApiKey);
  const running = Boolean(state.status?.running);
  const models = (state.models?.models ?? []).filter(isSelectableModel);
  const rates = state.models?.rates ?? {};

  const warn = running
    ? ''
    : note('本应用代理未运行，Trae 添加模型时的连通性校验会失败；请先到概览页启动代理。', 'warn');

  const endpointRow = `
    <div class="trae-field">
      <span class="trae-label">请求地址</span>
      <code class="trae-value">${endpoint ? esc(endpoint) : '<span class="dim">地址读取中</span>'}</code>
      <button class="small" type="button" data-action="copy-text" data-text="${esc(endpoint)}"
              data-label="请求地址"${endpoint ? '' : ' disabled'}>复制地址</button>
    </div>`;
  const keyRow = `
    <div class="trae-field">
      <span class="trae-label">API 密钥</span>
      <code class="trae-value">${esc(access?.apiKeyMasked ?? '—')}</code>
      <button class="small" type="button" data-action="copy" data-kind="api_key"
              ${hasKey ? '' : ' disabled'}>复制密钥</button>
    </div>`;

  const modelsSection = models.length
    ? `<div class="model-card-list">${models.map((model) => traeModelCard(model, rates[model])).join('')}</div>`
    : emptyState('还没有可用模型清单', '先到概览页「可用模型」弹窗同步');

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">手动配置</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">OpenAI Chat Completions</span>
      </div>
      ${warn}
      <div class="trae-fields">
        ${endpointRow}
        ${keyRow}
      </div>
      ${modelsSection}
      <div class="wb-hint">在 Trae 中打开「设置 → 模型 → 添加模型 → 自定义模型」：API 格式选 OpenAI Chat Completions，请求地址填上方完整 URL，模型 ID 点击下方模型卡复制，API 密钥填上方密钥。添加时 Trae 会立即请求该地址校验连通性。</div>
    </div>`;
}

/** 手动配置卡里的模型卡：点击复制模型 ID（与可用模型弹窗同款）。 */
function traeModelCard(model: string, rate: number | undefined): string {
  return (
    `<button class="model-card" type="button" data-action="copy-model"` +
    ` data-model="${esc(model)}" title="点击复制「${esc(model)}」">` +
    `<span class="model-card-name" title="${esc(model)}">${esc(model)}</span>` +
    rateLabel(rate) +
    `</button>`
  );
}

/**
 * Codex 重启确认弹窗。Codex 只在启动时读一次配置，应用 / 取消接入后的变更要重启
 * 才生效 —— 弹窗只问「现在重启吗」，按变更类型（写入 / 取消接入）区分说明。
 * 「稍后」只是关掉弹窗，配置不回退；点遮罩不关（只认按钮），避免误触丢掉提醒。
 */
export function codexRestartModal(state: AppState): string {
  if (!state.codexRestartPrompt) return '';
  const text =
    state.codexRestartPrompt === 'applied'
      ? 'Codex 的模型配置已更新，它只在启动时读取配置。强制重启会直接结束 ChatGPT（Codex）的进程并重新拉起，未保存的会话会丢失。'
      : '本应用的 Codex 配置已移除，接管前的配置已还原。它只在启动时读取配置，强制重启会直接结束 ChatGPT（Codex）的进程并重新拉起；未保存的会话会丢失。';
  return `
    <div class="modal-backdrop">
      <div class="modal-card" role="alertdialog" aria-modal="true" aria-label="重启 Codex 应用">
        <div class="modal-title">重启 Codex 应用</div>
        <p class="modal-text">${text}</p>
        <div class="modal-actions">
          <button class="small" type="button" data-action="codex-restart-dismiss">稍后</button>
          <button class="small primary" type="button" data-action="codex-restart-confirm">重启</button>
        </div>
      </div>
    </div>`;
}
