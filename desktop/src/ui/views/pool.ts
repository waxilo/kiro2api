// 云池：跨机器共享同一批 Kiro 账号凭据（服务端见仓库 `server/`）。
//
// 一台设备可以绑定**多个**云池，并且可以同时是某些池的主设备、另一些池的从设备：
//   * 主设备池：本机上传账号创建，负责该池账号的增删与续签（续签后上传云端），
//     可进入「云端管理」管理该池的从设备；
//   * 从设备池：输入主设备分享的池 uuid 申请绑定（首次需要该池主设备同意），只定时
//     ping 拉取最新 token 列表、不续签。
//
// 所有池的账号都汇总到「账号」页（按来源标签区分，按池隔离目录），本页只按池列出
// 每张绑定卡片，并提供创建 / 绑定新池的入口（可多次）。管理操作在「云端管理」页
// （仅主设备池可见）。
import { esc } from '../../core/format';
import type { AccountInfo, PoolInfo } from '../../core/types';
import {
  ACTION,
  selectedPoolContributeIds,
  selectedPoolUploadIds,
  uploadableAccounts,
} from '../../state/actions';
import type { AppState } from '../../state/app-state';
import { ICON } from '../shared/icons';
import { actionAttrs, kv, kvList, mono, note, tonePill } from '../shared/render';
import type { ViewSpec } from './types';

function formatMs(ms: number | null): string {
  if (!ms) return '—';
  return new Date(ms).toLocaleString();
}

function pickRow(
  account: AccountInfo,
  checked: boolean,
  action = 'pool-toggle-account',
  uuid?: string,
): string {
  const poolAttr = uuid ? ` data-uuid="${esc(uuid)}"` : '';
  return `
    <button class="pool-pick${checked ? ' is-checked' : ''}" type="button"
            data-action="${action}" data-id="${esc(account.id)}"${poolAttr}
            aria-pressed="${checked}">
      <span class="pool-check">${ICON.check}</span>
      <span class="pool-pick-text">
        <span class="pool-pick-name">${esc(account.label)}</span>
        <span class="pool-pick-meta">${esc(
          [account.provider ?? account.authMethod ?? '', account.region ?? '', account.usable ? '可用' : '不可用']
            .filter(Boolean)
            .join(' · '),
        )}</span>
      </span>
    </button>`;
}

/** 一张已绑定池的卡片：主设备（可管理 + 续签） / 从设备等待同意 / 从设备正常同步。 */
function poolCard(state: AppState, pool: PoolInfo): string {
  const isMaster = pool.role === 'master';
  const rolePill = isMaster
    ? tonePill('ok', '主设备')
    : pool.pending
      ? tonePill('warn', '等待主设备同意')
      : tonePill('ok', '从设备');

  let roleText: string;
  if (isMaster) roleText = '主设备 · 本机续签上传';
  else if (pool.pending) roleText = '从设备 · 等待主设备同意';
  else roleText = '从设备 · 仅拉取';

  const rows = [
    kv('池 UUID', mono(pool.uuid)),
    kv('角色', esc(roleText)),
    !isMaster ? kv('主设备', esc(pool.masterName ?? '—')) : null,
    !isMaster && pool.remark ? kv('我的备注', esc(pool.remark)) : null,
    kv('服务地址', mono(pool.serverUrl)),
    kv('上次 ping', esc(formatMs(pool.lastSyncAt))),
    pool.note ? kv('最近结论', esc(pool.note)) : null,
  ].filter((row): row is string => row !== null);

  const syncLabel = isMaster || !pool.pending ? '立即 ping' : '刷新申请状态';
  let actions = `<button data-action="pool-sync" data-uuid="${esc(pool.uuid)}"
                          ${actionAttrs(state, ACTION.poolSync)}>${syncLabel}</button>`;

  if (isMaster) {
    const confirming = state.poolConfirmDelete === pool.uuid;
    const deleteArea = confirming
      ? `<button class="danger" data-action="pool-delete" data-uuid="${esc(pool.uuid)}"
                 ${actionAttrs(state, ACTION.poolDelete)}>确认删除云池（所有从设备都会失效）</button>
         <button class="ghost" data-action="pool-delete-cancel">取消</button>`
      : `<button class="danger" data-action="pool-delete" data-uuid="${esc(pool.uuid)}"
                 ${actionAttrs(state, ACTION.poolDelete)}>删除云池</button>`;
    actions =
      `<button data-action="pool-goto-cloud" data-uuid="${esc(pool.uuid)}">进入云端管理</button>` +
      actions +
      `<button class="ghost" data-action="pool-unbind" data-uuid="${esc(pool.uuid)}"
               ${actionAttrs(state, ACTION.poolUnbind)}>仅本机解绑</button>` +
      deleteArea;
  } else {
    actions += `<button class="ghost" data-action="pool-unbind" data-uuid="${esc(pool.uuid)}"
                        ${actionAttrs(state, ACTION.poolUnbind)}>${
                          pool.pending ? '取消绑定' : '解绑本机'
                        }</button>`;
  }

  const foot = pool.pending
    ? '通过后自动拉取该池账号。'
    : isMaster
      ? ''
      : '每 2 分钟拉取一次，本机不续签；被移除后自动解绑。';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">云池</span>
        ${rolePill}
        ${isMaster ? tonePill('ok', '本机续签') : ''}
        <span class="card-head-spacer"></span>
      </div>
      ${kvList(rows)}
      <div class="btn-row card-actions">${actions}</div>
      ${isMaster || pool.pending ? '' : contributeBlock(state, pool)}
      ${foot ? note(foot) : ''}
    </div>`;
}

/** 从设备池（已同意）：把本机「登录的账号」上传到主设备的该云池。 */
function contributeBlock(state: AppState, pool: PoolInfo): string {
  const candidates = uploadableAccounts(state);
  const selected = new Set(selectedPoolContributeIds(state, pool.uuid));
  const picks = candidates.length
    ? `<div class="pool-pick-list">${candidates
        .map((account) => pickRow(account, selected.has(account.id), 'pool-contribute-toggle', pool.uuid))
        .join('')}</div>`
    : note(
        state.accounts
          ? '没有可上传的登录账号，请先到「账号」页登录。'
          : '正在扫描本机的账号…',
      );

  return `
    <div class="pool-contribute">
      <div class="cloud-section-head">
        <span>上传本机登录账号到该云池</span>
        <span class="cloud-count">${selected.size}/${candidates.length}</span>
      </div>
      ${picks}
      <div class="btn-row card-actions">
        <button class="primary" data-action="pool-contribute" data-uuid="${esc(pool.uuid)}"
                ${actionAttrs(state, ACTION.poolContribute)}${candidates.length ? '' : ' disabled'}>
          上传到该云池${selected.size ? `（${selected.size} 个）` : ''}
        </button>
      </div>
    </div>`;
}

function createCard(state: AppState): string {
  const candidates = uploadableAccounts(state);
  const selected = new Set(selectedPoolUploadIds(state));
  const picks = candidates.length
    ? `<div class="pool-pick-list">${candidates
        .map((account) => pickRow(account, selected.has(account.id)))
        .join('')}</div>`
    : note(
        state.accounts
          ? '没有可上传的登录账号，请先到「账号」页登录。'
          : '正在扫描本机的账号…',
      );

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">创建新云池（本机为池主设备）</span>
        <span class="card-head-spacer"></span>
      </div>
      ${picks}
      <div class="btn-row card-actions">
        <button class="primary" data-action="pool-upload"
                ${actionAttrs(state, ACTION.poolUpload)}${candidates.length ? '' : ' disabled'}>
          上传并创建云池${selected.size ? `（${selected.size} 个）` : ''}
        </button>
      </div>
      ${note(
        '上传后账号从「登录」移入该池，由本机续签；把池 UUID 分享给其它设备即可申请绑定。',
      )}
    </div>`;
}

function bindCard(state: AppState): string {
  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">绑定已有云池（本机为该池从设备）</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">输入主设备分享的池 UUID</span>
      </div>
      <label class="field is-row">
        <span>池 UUID</span>
        <input id="pool-bind-uuid" type="text" spellcheck="false"
               placeholder="xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
               value="${esc(state.poolBindUuid)}" />
      </label>
      <div class="btn-row card-actions">
        <button data-action="pool-bind" ${actionAttrs(state, ACTION.poolBind)}>申请绑定</button>
      </div>
      ${note('首次绑定需主设备同意；通过后自动拉取账号，本机不续签。')}
    </div>`;
}

export const poolView: ViewSpec = {
  id: 'pool',
  label: '云池',
  title: '云池',
  desc: '主设备续签上传，从设备只拉取',

  head: () => '',

  body: (state) => {
    if (!state.pool) {
      return note('正在读取云池状态…');
    }
    const pools = state.pool.pools;
    const bound = pools.length
      ? pools.map((pool) => poolCard(state, pool)).join('')
      : note('还没有绑定云池：在下方创建或申请绑定。');
    // 本机已有主设备池后不再提供「创建新云池」入口：池已存在，新账号改从「云端管理」添加。
    const create = pools.some((pool) => pool.role === 'master') ? '' : createCard(state);
    return `${bound}${create}${bindCard(state)}`;
  },
};
