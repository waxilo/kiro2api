// 云池：跨机器共享同一批 Kiro 账号凭据（服务端见仓库 `server/`）。
//
// 一台设备可以绑定**多个**云池，并且可以同时是某些池的主设备、另一些池的从设备：
//   * 主设备池：本机上传账号创建，负责该池账号的增删与续签（续签后上传云端），
//     可进入「云端管理」管理该池的从设备；
//   * 从设备池：输入主设备分享的池 uuid 申请绑定（首次需要该池主设备同意），只定时
//     ping 拉取最新 token 列表、不续签。
//
// 所有池的账号都汇总到「账号」页的「云池」分组（按池隔离目录），本页按池列出每张
// 绑定卡片，并提供创建 / 绑定新池的入口（可多次）。云端账号列表也只读汇总展示，
// 管理操作在「云端管理」页（仅主设备池可见）。
import { esc } from '../../core/format';
import type { AccountInfo, PoolInfo, PoolStatus } from '../../core/types';
import { ACTION, selectedPoolUploadIds, uploadableAccounts } from '../../state/actions';
import type { AppState } from '../../state/app-state';
import { ICON } from '../shared/icons';
import { actionAttrs, kv, kvList, mono, note, tonePill } from '../shared/render';
import type { ViewSpec } from './types';

function formatMs(ms: number | null): string {
  if (!ms) return '—';
  return new Date(ms).toLocaleString();
}

function serverInputValue(state: AppState): string {
  return state.poolServerInput ?? state.pool?.serverUrl ?? '';
}

function pickRow(account: AccountInfo, checked: boolean): string {
  return `
    <button class="pool-pick${checked ? ' is-checked' : ''}" type="button"
            data-action="pool-toggle-account" data-id="${esc(account.id)}"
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

/** 池内设备目录：主设备 + 已同意从设备（名称、角色、备注），随 pong 刷新。 */
function peersBlock(pool: PoolInfo, deviceId: string): string {
  if (!pool.peers.length) return '';
  const rows = pool.peers
    .map((peer) => {
      const self = peer.deviceId === deviceId;
      const master = peer.role === 'master';
      return `
        <div class="pool-peer${self ? ' is-self' : ''}">
          <div class="pool-peer-text">
            <div class="pool-peer-name">
              <span title="${esc(peer.name)}">${esc(peer.name)}</span>
              ${tonePill(master ? 'ok' : 'off', master ? '主设备' : '从设备')}
              ${self ? tonePill('ok', '本机') : ''}
            </div>
            <div class="pool-peer-meta">${esc(peer.deviceId)}${
              peer.remark ? ` · 备注：${esc(peer.remark)}` : ''
            }</div>
          </div>
        </div>`;
    })
    .join('');
  return `
    <div class="pool-peers">
      <div class="pool-peers-head">池内设备 · ${pool.peers.length} 台（名称来自各设备自报，备注由主设备填写）</div>
      <div class="pool-peer-list">${rows}</div>
    </div>`;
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
  if (isMaster) roleText = '主设备（本机续签并上传，可管理云端账号与从设备）';
  else if (pool.pending) roleText = '从设备（等待主设备同意）';
  else roleText = '从设备（仅从云端拉取，不续签）';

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

  const foot = isMaster
    ? '主设备负责该池云端账号的增删、从设备审批（「云端管理」）以及**续签**：本机保活 / 代理路径发现' +
      '池里令牌快过期时就地续签，并把新令牌上传回该池，从设备下一轮 ping 拿到最新一份。' +
      '仅本机解绑会保留服务端池，但本机不再能续签 / 管理它；删除云池会让所有绑定设备失效。'
    : pool.pending
      ? '已用池 UUID 提交绑定申请。主设备同意前，本机不会拿到任何云端令牌；' +
        '同意后下一次 ping（每 2 分钟一轮）会自动把该池账号拉下来。'
      : '本机定时 ping 该池（每 2 分钟一轮），pong 返回最新 token 列表并落盘；本机不续签该池账号' +
        ' —— 续签由该池主设备完成后上传云端。若被主设备移除，下一次 ping 会返回 401，本机自动解除该池绑定并清掉该池的云端账号。';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">云池</span>
        ${rolePill}
        ${isMaster ? tonePill('ok', '本机续签') : ''}
        <span class="card-head-spacer"></span>
        <span class="card-sub">${
          isMaster ? '从设备凭池 UUID 申请，需在本机同意' : '账号增删与设备管理由该池主设备负责'
        }</span>
      </div>
      ${kvList(rows)}
      <div class="btn-row card-actions">${actions}</div>
      ${peersBlock(pool, state.pool?.deviceId ?? '')}
      ${note(foot)}
    </div>`;
}

function serverCard(state: AppState): string {
  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">云池服务</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">远程域名请求 · 服务端见仓库 server/</span>
      </div>
      <label class="field is-row">
        <span>默认服务地址</span>
        <input id="pool-server-url" type="text" spellcheck="false" placeholder="https://kiro-pool.sloan.dpdns.org"
               value="${esc(serverInputValue(state))}" />
      </label>
      <div class="btn-row card-actions">
        <button class="ghost" data-action="pool-save-server"
                ${actionAttrs(state, ACTION.poolSaveServer)}>保存地址</button>
      </div>
      ${note(
        '新建 / 绑定云池时默认走远端域名 <code>https://kiro-pool.sloan.dpdns.org</code>（与 WorkBuddy 助手同一套' +
          '网关域名模式，服务端仍在仓库 <code>server/</code>，容器接入共享网关 <code>gw_default</code> 后按 Host 转发；' +
          '远程请求一律走 HTTPS 域名，不依赖本机回环地址）。已绑定的池各自记住自己的服务地址，不受修改影响；' +
          '本机调试可自行改成 <code>http://127.0.0.1:8787</code>。' +
          '未绑定云池的账号由本机自己续签；池里的账号只在主设备那台机器续签并上传云端，从设备只拉取。' +
          '池 UUID 与设备凭据一起决定能不能读到整池令牌。',
      )}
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
          ? '还没有可上传的「登录的账号」。请先到「账号」页登录一个账号（桌面端与 kiro-cli 账号不能上传）。'
          : '正在扫描本机的账号…',
      );

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">创建新云池（本机为池主设备）</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">服务端颁发池 UUID · 可创建多个池</span>
      </div>
      ${picks}
      <div class="btn-row card-actions">
        <button class="primary" data-action="pool-upload"
                ${actionAttrs(state, ACTION.poolUpload)}${candidates.length ? '' : ' disabled'}>
          上传并创建云池${selected.size ? `（${selected.size} 个）` : ''}
        </button>
      </div>
      ${note(
        '只能上传「登录的账号」（由本应用管理的独立凭据）。上传成功后它们会从「登录的账号」移入该池的云端账号，' +
          '之后由本机（该池主设备）统一续签并上传云端。创建者即主设备，可在「云端管理」里管理该池的云端账号与从设备；' +
          '把池 UUID 分享给其它设备，对方申请后需要在本机同意。本机已绑定其它池也可继续创建新池。',
      )}
    </div>`;
}

function bindCard(state: AppState): string {
  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">绑定已有云池（本机为该池从设备）</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">输入主设备分享的池 UUID · 可绑定多个池</span>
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
      ${note(
        '首次绑定某个池需要该池主设备在「云端管理」里同意：提交后在该池卡片上显示「等待主设备同意」，' +
          '同意后自动拉取该池账号到「账号 → 云池」并可直接选中给代理用。' +
          '从设备池的账号不能在本机续签 —— 由该池主设备续签并上传云端，本机只每 2 分钟 ping 一次获取最新 token 列表。' +
          '同一台设备可以同时绑定多个池（主 / 从都行），账号汇总到「账号」页。',
      )}
    </div>`;
}

function cloudAccountsCard(state: AppState): string {
  const pools: PoolStatus | null = state.pool;
  const cloud = (state.accounts?.accounts ?? []).filter((account) => account.source === 'cloud');
  const rows = cloud.length
    ? `<div class="account-list">${cloud
        .map((account) => {
          const bound = pools?.pools.find((pool) => pool.uuid === account.poolUuid);
          const poolLabel = account.poolUuid ? `池 ${account.poolUuid.slice(0, 8)}` : '云池';
          const roleTag = bound ? (bound.role === 'master' ? ' · 主设备' : ' · 从设备') : '';
          return `
        <div class="account-row${account.selected ? ' is-selected' : ''}${account.usable ? '' : ' is-stale'}">
          <span class="account-mark">${ICON.pool}</span>
          <div class="account-text">
            <div class="account-name">
              <span class="account-label" title="${esc(account.label)}">${esc(account.label)}</span>
              ${account.selected ? '<span class="pill ok"><span class="pill-dot"></span>使用中</span>' : ''}
              ${account.usable ? '' : '<span class="pill warn"><span class="pill-dot"></span>不可用</span>'}
            </div>
            <div class="account-meta">
              <span>${esc(account.provider ?? account.authMethod ?? 'Kiro 账号')}</span>
              <span class="dot">·</span><span>${esc(poolLabel + roleTag)}</span>
              ${account.region ? `<span class="dot">·</span><span>区域 ${esc(account.region)}</span>` : ''}
              ${account.expiresAt ? `<span class="dot">·</span><span>到期 ${esc(new Date(account.expiresAt).toLocaleString())}</span>` : ''}
            </div>
          </div>
        </div>`;
        })
        .join('')}</div>`
    : note('还没有云端账号：等下一轮 ping，或主设备还没有往池里添加账号。');

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">全部池里的账号（汇总）</span>
        <span class="card-head-spacer"></span>
        <span class="card-sub">${cloud.length ? `${cloud.length} 个 · ` : ''}多池账号汇总展示，切换在「账号」页</span>
      </div>
      ${rows}
      ${note(
        '这里汇总展示本机绑定的全部池（主设备池 + 从设备池）的云端账号。主设备池的账号由本机续签并可管理；' +
          '从设备池的账号只从云端拉取、不能在本机续签。云端账号的增删只在「云端管理」页对本机为主设备的池开放。',
      )}
    </div>`;
}

export const poolView: ViewSpec = {
  id: 'pool',
  label: '云池',
  title: '云池',
  desc: '创建 / 绑定多个云池：主设备池由本机续签并上传、可管理云端账号与从设备；从设备池只从云端拉取不续签',

  head: () => '',

  body: (state) => {
    if (!state.pool) {
      return note('正在读取云池状态…');
    }
    const pools = state.pool.pools;
    const bound = pools.length
      ? pools.map((pool) => poolCard(state, pool)).join('')
      : note('还没有绑定任何云池。可以在下面上传账号创建新云池，或输入主设备分享的池 UUID 申请绑定。');
    return `${bound}${createCard(state)}${bindCard(state)}${serverCard(state)}${cloudAccountsCard(state)}`;
  },
};
