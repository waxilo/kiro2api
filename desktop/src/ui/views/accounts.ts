// 账号：按使用模式调度全部账号（单账号 / 顺序轮询 / 积分轮询）。
//
// 所有来源的账号放在一张大列表里，靠名字旁的来源标签区分「归谁管」：
//   * 登录 —— 本应用发起的设备码登录，凭据存在自己的数据目录，由本应用续期；
//   * kiro-cli —— 从 CLI 的凭据库导入副本，续期**写回原库**，两边始终同一份；
//   * 桌面端 —— 就地使用 IDE 的共享缓存，不复制、也不代续（代续会让两边互相顶掉）；
//   * 云池 —— 从各云池同步下来的账号，主设备续签并上传、从设备只拉取。
//
// 同一账号（同邮箱 + 同服务商 + 同区域）的多个来源合并成一行、标签并排展示；
// 行内数据取固定来源优先级最高的那条（登录 > 云池 > 桌面端 > kiro-cli），
// 不随积分刷新跳变；调度仍按各来源自己的 id。
//
// 来源标签与状态胶囊同处 `.account-name` 的 22px 固定行高内，不撑高行。
import { esc, localTime, remainingUntil } from '../../core/format';
import type { AccountInfo, AccountSource, UsageMode } from '../../core/types';
import { ACTION, USAGE_MODE_LABEL } from '../../state/actions';
import type { AppState } from '../../state/app-state';
import { ICON } from '../shared/icons';
import { actionAttrs, emptyState, note } from '../shared/render';
import type { ViewSpec } from './types';

const MODE_ORDER: UsageMode[] = ['single', 'sequential', 'credit'];

/** 每种模式的一句话说明（显示在分段控件下方）。 */
const MODE_DESC: Record<UsageMode, string> = {
  single: '只使用「设为优先」的账号；积分用尽后直接停止，不切换到其它账号。',
  sequential: '按下方账号顺序使用：第一个用完或不可用才切到下一个；拖拽账号行可调整顺序。',
  credit: '按剩余积分从高到低选账号；同分时「设为优先」的账号在前。',
};

function modeSwitch(state: AppState, mode: UsageMode): string {
  const tabs = MODE_ORDER.map(
    (item) => `<button class="tab${item === mode ? ' is-active' : ''}" data-action="usage-mode"
        data-mode="${item}" aria-pressed="${item === mode}"
        ${actionAttrs(state, ACTION.setUsageMode)}>${USAGE_MODE_LABEL[item]}</button>`,
  ).join('');
  return `
    <div class="account-mode">
      <div class="tabs" role="group" aria-label="使用模式">${tabs}</div>
      <p class="account-mode-desc">${MODE_DESC[mode]}</p>
    </div>`;
}

const SOURCE_TAG: Record<AccountSource, string> = {
  login: '登录',
  cli: 'kiro-cli',
  desktop: '桌面端',
  cloud: '云池',
};

/** 合并行取哪条来源的数据（数字越小优先级越高）。 */
const SOURCE_PRIORITY: Record<AccountSource, number> = {
  login: 0,
  cloud: 1,
  desktop: 2,
  cli: 3,
};

interface AccountGroup {
  /** 分组键：同邮箱 + 同服务商 + 同区域。 */
  key: string;
  /** 行内数据与「设为优先」指向的主条目。 */
  primary: AccountInfo;
  /** 组内全部来源条目（保持列表原顺序）。 */
  members: AccountInfo[];
}

/** 同一账号的多个来源合并成一组；未识别到邮箱的账号各自独立成组。 */
function groupAccounts(accounts: AccountInfo[]): AccountGroup[] {
  const groups: AccountGroup[] = [];
  const byKey = new Map<string, AccountGroup>();
  for (const account of accounts) {
    const email = account.email?.trim().toLowerCase();
    const key = email
      ? `${email}|${account.provider ?? ''}|${account.region ?? ''}`
      : `id:${account.id}`;
    let group = byKey.get(key);
    if (!group) {
      group = { key, primary: account, members: [] };
      byKey.set(key, group);
      groups.push(group);
    }
    group.members.push(account);
    if (SOURCE_PRIORITY[account.source] < SOURCE_PRIORITY[group.primary.source]) {
      group.primary = account;
    }
  }
  return groups;
}

function providerName(account: AccountInfo): string {
  switch (account.provider) {
    case 'BuilderId':
      return 'Builder ID';
    case 'Enterprise':
      return 'IAM Identity Center';
    default:
      return account.authMethod === 'social' ? '社交登录' : 'IdC';
  }
}

function formatCredits(value: number): string {
  return Number.isInteger(value) ? String(value) : value.toFixed(1);
}

function accountRow(group: AccountGroup, state: AppState, mode: UsageMode): string {
  const account = group.primary;
  const sequential = mode === 'sequential';
  const credits =
    account.remainingCredits === null
      ? ''
      : `剩余积分 ${formatCredits(account.remainingCredits)}${
          account.usageLimit === null ? '' : ` / ${formatCredits(account.usageLimit)}`
        }`;
  const meta = [
    credits,
    providerName(account),
    account.region ? `区域 ${account.region}` : '',
    account.plan ?? '',
    // 多池聚合时标出来源池（短 tag），同邮箱出现在不同池也能一眼区分
    account.poolUuid ? `池 ${account.poolUuid.slice(0, 8)}` : '',
  ].filter(Boolean);
  const expiry = account.expiresAt
    ? `到期 ${localTime(account.expiresAt)}（${remainingUntil(account.expiresAt)}）`
    : '';

  // 来源标签：同账号的多个来源并排展示（登录 / kiro-cli / 桌面端 / 云池）
  const tags = group.members
    .map((member) => `<span class="pill off">${SOURCE_TAG[member.source]}</span>`)
    .join('');

  // 选中标记只有一种写法（与导航、模型卡同一个「选中」语义）；
  // 不可用则单独一颗警示胶囊 —— 它解释的是「为什么这颗按钮点了可能失败」。
  // 顺序轮询按列表顺序选号，选中与「设为优先」都不参与，所以一并隐藏。
  const selectedAny = group.members.some((member) => member.selected);
  const badges = [
    selectedAny && !sequential
      ? '<span class="pill ok"><span class="pill-dot"></span>默认优先</span>'
      : '',
    !account.usable ? '<span class="pill warn"><span class="pill-dot"></span>不可用</span>' : '',
    account.creditsExhausted
      ? '<span class="pill err"><span class="pill-dot"></span>积分已用尽</span>'
      : '',
  ].join('');

  // 「退出登录」只出现在登录账号上：桌面端归 IDE、CLI 归 kiro-cli，
  // 在这边删掉目录不会让它们退出登录，下一次扫描又会扫回来。
  // 云池账号统一在「云端管理」页管理，本页不提供移除入口。
  const loginAccount = group.members.find(
    (member) => member.source === 'login' && member.removable,
  );
  const remove = loginAccount
    ? `<button class="small ghost" data-action="account-remove" data-id="${esc(loginAccount.id)}"
               ${actionAttrs(state, ACTION.removeAccount)}>退出登录</button>`
    : '';
  const select =
    sequential || selectedAny
      ? ''
      : `<button class="small" data-action="account-select" data-id="${esc(account.id)}"
               ${actionAttrs(state, ACTION.selectAccount)}>设为优先</button>`;
  // 顺序轮询模式：行首显示拖拽手柄，整行可拖拽重排（事件见 shell.ts）。
  // 合并行拖拽时整组一起移动：`data-account-ids` 带上组内全部 id。
  const grip = sequential
    ? `<span class="account-grip" title="拖拽调整顺序" aria-hidden="true">${ICON.grip}</span>`
    : '';
  const selected = selectedAny && !sequential;
  const dragAttrs = sequential
    ? ` data-account-id="${esc(account.id)}" data-account-ids="${esc(
        group.members.map((member) => member.id).join(','),
      )}"`
    : '';

  return `
    <div class="account-row${selected ? ' is-selected' : ''}${account.usable ? '' : ' is-stale'}"${dragAttrs}>
      ${grip}
      <span class="account-mark">${ICON.account}</span>
      <div class="account-text">
        <div class="account-name">
          <span class="account-label" title="${esc(account.label)}">${esc(account.label)}</span>
          ${tags}
          ${badges}
        </div>
        <div class="account-meta">
          ${meta.map((item) => `<span>${esc(item)}</span>`).join('<span class="dot">·</span>')}
          ${expiry ? `<span class="dot">·</span><span>${esc(expiry)}</span>` : ''}
        </div>
      </div>
      <div class="account-tools">${select}${remove}</div>
    </div>`;
}

/** 积分轮询模式按剩余积分倒序展示：积分多的在前，未知积分的排最后。 */
function byCreditsDesc(left: AccountGroup, right: AccountGroup): number {
  const a = left.primary.remainingCredits;
  const b = right.primary.remainingCredits;
  if (a === null && b === null) return 0;
  if (a === null) return 1;
  if (b === null) return -1;
  return b - a;
}

export const accountsView: ViewSpec = {
  id: 'accounts',
  label: '账号',
  title: '账号',
  desc: '按使用模式调度全部账号：单账号、顺序轮询或积分轮询',

  // 刷新放在这里而不是自动轮询：用户在 IDE / 终端里登录完，回来点一下就能看到。
  // 首屏那次扫描由分区导航触发（见 `state/actions` 的 `navigate`）。
  head: () =>
    `<button class="small ghost" data-action="refresh">重新扫描</button>` +
    `<button class="primary" data-action="open-modal" data-modal="login">登录账号</button>`,

  body: (state) => {
    if (!state.accounts) {
      return note('正在扫描本机的账号…');
    }
    const accounts = state.accounts.accounts;
    const groups = groupAccounts(accounts);
    const mode = state.accounts.usageMode;
    // 积分轮询：列表按剩余积分倒序展示（调度本身也按积分选号）。
    if (mode === 'credit') groups.sort(byCreditsDesc);
    const body = groups.length
      ? `<div class="account-list">${groups
          .map((group) => accountRow(group, state, mode))
          .join('')}</div>`
      : emptyState(
          '还没有任何账号',
          '点右上角「登录账号」，或先在终端执行 kiro-cli login / 打开 Kiro IDE 登录一次后点「重新扫描」',
          ICON.account,
        );
    return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">全部账号</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">${groups.length} 个</span>
      </div>
      ${modeSwitch(state, mode)}
      ${body}
      <p class="account-foot">登录账号由本应用续期；kiro-cli 续期写回原库、两边共用一份；桌面端就地使用 IDE 缓存、不代续；云池账号由所属池主设备续期，从设备只拉取。桌面端与 kiro-cli 账号不能在这里删除；云池账号在「云端管理」页管理。</p>
    </div>`;
  },
};
