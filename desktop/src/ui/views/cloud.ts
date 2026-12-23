// 云端管理（仅主设备池可见）：管理云池里的云端账号与从设备。
//
// 一台设备可以同时是多个池的主设备，也可以同时是从设备（从设备池不出现在这里）：
// 本页只列出 `role === 'master'` 的池，并在多个主设备池之间提供切换。四块内容：
//   1. 池切换条（有多个主设备池时才显示）；
//   2. 云池信息：池 UUID / 主设备 / 服务地址 / 上次 ping；
//   3. 从设备：待审批（同意 / 移除）、已同意（移除）、已移除（重新同意）；
//   4. 云端账号：列出**该池**的账号并支持从池里删除，以及把本机新登录的账号添加进该池。
import { esc } from '../../core/format';
import type { AccountInfo, CloudDevice, PoolInfo } from '../../core/types';
import { ACTION, selectedCloudAddIds, uploadableAccounts } from '../../state/actions';
import type { AppState } from '../../state/app-state';
import { ICON } from '../shared/icons';
import { actionAttrs, kv, kvList, mono, note, tonePill } from '../shared/render';
import type { ViewSpec } from './types';

function formatMs(ms: number | null): string {
  if (!ms) return '—';
  return new Date(ms).toLocaleString();
}

function masterPools(state: AppState): PoolInfo[] {
  return (state.pool?.pools ?? []).filter((pool) => pool.role === 'master');
}

function selectedPool(state: AppState): PoolInfo | null {
  const masters = masterPools(state);
  if (!masters.length) return null;
  return masters.find((pool) => pool.uuid === state.cloudPoolUuid) ?? masters[0];
}

function statusPill(status: CloudDevice['status']): string {
  if (status === 'approved') return tonePill('ok', '已同意');
  if (status === 'pending') return tonePill('warn', '待审批');
  return tonePill('warn', '已移除');
}

function deviceRow(device: CloudDevice, state: AppState): string {
  const meta = [
    `设备 ${device.deviceId}`,
    device.status === 'pending'
      ? `申请于 ${formatMs(device.createdAt)}`
      : device.status === 'approved'
        ? `同意于 ${formatMs(device.approvedAt)}${
            device.lastSeenAt ? ` · 最近 ping ${formatMs(device.lastSeenAt)}` : ' · 尚未 ping'
          }`
        : `移除于 ${formatMs(device.removedAt)}`,
  ].join(' · ');

  const editing = state.cloudRemarkEdit?.deviceId === device.deviceId;
  const confirming = state.cloudConfirmDeviceId === device.deviceId;

  let tools = '';
  if (device.status === 'pending') {
    tools =
      `<button class="small primary" data-action="cloud-approve-device" data-id="${esc(device.deviceId)}"
               ${actionAttrs(state, ACTION.cloudApproveDevice)}>同意接入</button>` +
      (confirming
        ? `<button class="small danger" data-action="cloud-remove-device" data-id="${esc(device.deviceId)}"
                   ${actionAttrs(state, ACTION.cloudRemoveDevice)}>确认移除</button>
           <button class="small ghost" data-action="cloud-remove-cancel">取消</button>`
        : `<button class="small ghost" data-action="cloud-remove-device" data-id="${esc(device.deviceId)}"
                   ${actionAttrs(state, ACTION.cloudRemoveDevice)}>移除</button>`);
  } else if (device.status === 'approved') {
    tools = confirming
      ? `<button class="small danger" data-action="cloud-remove-device" data-id="${esc(device.deviceId)}"
                 ${actionAttrs(state, ACTION.cloudRemoveDevice)}>确认移除（对方下次 ping 将 401）</button>
         <button class="small ghost" data-action="cloud-remove-cancel">取消</button>`
      : `<button class="small ghost" data-action="cloud-remove-device" data-id="${esc(device.deviceId)}"
                 ${actionAttrs(state, ACTION.cloudRemoveDevice)}>移除</button>`;
  } else {
    tools =
      `<button class="small" data-action="cloud-approve-device" data-id="${esc(device.deviceId)}"
               ${actionAttrs(state, ACTION.cloudApproveDevice)}>重新同意</button>`;
  }
  // 编辑备注时不显示「备注」按钮（编辑区自带保存 / 取消）
  if (!editing) {
    tools =
      `<button class="small ghost" data-action="cloud-edit-remark" data-id="${esc(device.deviceId)}">${
        device.remark ? '改备注' : '备注'
      }</button>` + tools;
  }

  const remarkTag = device.remark
    ? `<span class="cloud-remark" title="主设备备注：${esc(device.remark)}">${esc(device.remark)}</span>`
    : '';

  const remarkEditor = editing
    ? `<div class="cloud-remark-edit">
         <input id="cloud-remark-input" type="text" spellcheck="false" maxlength="120"
                placeholder="给这台设备写个备注，例如「张三的 MacBook」"
                value="${esc(state.cloudRemarkEdit?.value ?? '')}" />
         <button class="small primary" data-action="cloud-save-remark"
                 ${actionAttrs(state, ACTION.cloudSetRemark)}>保存</button>
         <button class="small ghost" data-action="cloud-cancel-remark">取消</button>
       </div>`
    : '';

  return `
    <div class="cloud-device">
      <div class="cloud-device-text">
        <div class="cloud-device-name">
          <span title="${esc(device.name)}">${esc(device.name)}</span>
          ${statusPill(device.status)}
          ${remarkTag}
        </div>
        <div class="cloud-device-meta">${esc(meta)}</div>
        ${remarkEditor}
      </div>
      <div class="cloud-device-actions">${tools}</div>
    </div>`;
}

function deviceSection(title: string, rows: CloudDevice[], state: AppState, empty: string): string {
  return `
    <div class="cloud-section">
      <div class="cloud-section-head">
        <span>${esc(title)}</span>
        <span class="cloud-count">${rows.length}</span>
      </div>
      ${
        rows.length
          ? `<div class="cloud-device-list">${rows.map((row) => deviceRow(row, state)).join('')}</div>`
          : note(empty)
      }
    </div>`;
}

function countAccounts(state: AppState, pool: PoolInfo): number {
  return (state.accounts?.accounts ?? []).filter(
    (account) => account.source === 'cloud' && account.poolUuid === pool.uuid,
  ).length;
}

function poolTabs(state: AppState, masters: PoolInfo[], selected: PoolInfo): string {
  if (masters.length <= 1) return '';
  const tabs = masters
    .map((pool) => {
      const active = pool.uuid === selected.uuid;
      return `<button class="cloud-pool-tab${active ? ' is-active' : ''}" type="button"
                data-action="cloud-select-pool" data-uuid="${esc(pool.uuid)}">
          <span class="mono">${esc(pool.uuid.slice(0, 8))}</span>
          <span class="cloud-pool-tab-meta">${countAccounts(state, pool)} 个账号</span>
        </button>`;
    })
    .join('');
  return `<div class="cloud-pool-tabs">${tabs}</div>`;
}

function devicesCard(state: AppState): string {
  const list = state.cloudDevices;
  if (!list) {
    return `
      <div class="card">
        <div class="card-head">
          <span class="card-title">从设备</span>
          <span class="card-head-spacer"></span>
          <span class="card-sub">读取中…</span>
        </div>
        ${note('正在读取该云池的从设备列表…')}
      </div>`;
  }
  const pending = list.devices.filter((d) => d.status === 'pending');
  const approved = list.devices.filter((d) => d.status === 'approved');
  const removed = list.devices.filter((d) => d.status === 'removed');
  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">从设备</span>
        ${
          pending.length
            ? tonePill('warn', `${pending.length} 台待审批`)
            : tonePill('ok', '全部已处理')
        }
        <span class="card-head-spacer"></span>
        <span class="card-sub">名称由设备自报；备注由主设备填写并随 pong 同步给该设备；移除后下一次 ping 返回 401</span>
      </div>
      ${deviceSection('待审批', pending, state, '没有新的绑定申请。从设备在「云池」页输入本池 UUID 后会出现在这里。')}
      ${deviceSection('已同意', approved, state, '还没有已同意的从设备。')}
      ${removed.length ? deviceSection('已移除', removed, state, '') : ''}
      ${note(
        '设备名取自各设备自己的主机名，「备注」由本机填写、只用于识别（例如「张三的 MacBook」）；' +
          '已同意设备的名称与备注会随 pong 同步给池内各设备。' +
          '移除后该设备的 ping 会返回 401（device_removed），它会自动解除本池绑定并清掉本池云端账号；' +
          '需要放行时点「重新同意」，对方下一轮 ping 会自动恢复同步。',
      )}
    </div>`;
}

function cloudAccountRow(account: AccountInfo, state: AppState): string {
  const confirming = state.cloudConfirmItemId === account.id;
  const meta = [
    account.provider ?? account.authMethod ?? 'Kiro 账号',
    account.region ? `区域 ${account.region}` : '',
    account.expiresAt ? `到期 ${new Date(account.expiresAt).toLocaleString()}` : '',
  ]
    .filter(Boolean)
    .join(' · ');
  const tools = confirming
    ? `<button class="small danger" data-action="cloud-remove-item" data-id="${esc(account.id)}"
               ${actionAttrs(state, ACTION.cloudRemoveItem)}>确认从云池删除</button>
       <button class="small ghost" data-action="cloud-remove-cancel">取消</button>`
    : `<button class="small ghost" data-action="cloud-remove-item" data-id="${esc(account.id)}"
               ${actionAttrs(state, ACTION.cloudRemoveItem)}>从云池删除</button>`;
  return `
    <div class="account-row${account.selected ? ' is-selected' : ''}${account.usable ? '' : ' is-stale'}">
      <span class="account-mark">${ICON.pool}</span>
      <div class="account-text">
        <div class="account-name">
          <span class="account-label" title="${esc(account.label)}">${esc(account.label)}</span>
          ${account.selected ? '<span class="pill ok"><span class="pill-dot"></span>使用中</span>' : ''}
          ${account.usable ? '' : '<span class="pill warn"><span class="pill-dot"></span>不可用</span>'}
        </div>
        <div class="account-meta">${esc(meta)}</div>
      </div>
      <div class="account-tools">${tools}</div>
    </div>`;
}

function pickRow(account: AccountInfo, checked: boolean): string {
  return `
    <button class="pool-pick${checked ? ' is-checked' : ''}" type="button"
            data-action="cloud-toggle-account" data-id="${esc(account.id)}"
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

function accountsCard(state: AppState, pool: PoolInfo): string {
  // 只展示当前选中的主设备池的账号：从设备池的账号不会出现在云端管理里
  const cloud = (state.accounts?.accounts ?? []).filter(
    (account) => account.source === 'cloud' && account.poolUuid === pool.uuid,
  );
  const candidates = uploadableAccounts(state);
  const selected = new Set(selectedCloudAddIds(state));

  const list = cloud.length
    ? `<div class="account-list">${cloud.map((account) => cloudAccountRow(account, state)).join('')}</div>`
    : note('该云池里还没有账号。可以在下面把本机「登录的账号」添加进来，或等下一次 ping 同步。');

  const addArea = candidates.length
    ? `<div class="pool-pick-list">${candidates.map((account) => pickRow(account, selected.has(account.id))).join('')}</div>`
    : note('本机没有可添加的「登录的账号」。先到「账号」页登录一个账号（桌面端 / kiro-cli 账号不能上传）。');

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">云端账号</span>
        ${cloud.length ? tonePill('ok', `${cloud.length} 个`) : ''}
        <span class="card-head-spacer"></span>
        <span class="card-sub">只显示当前主设备池 · 增删立即生效；该池各设备下一轮 ping 自动同步</span>
      </div>
      ${list}
      <div class="cloud-add">
        <div class="cloud-section-head">
          <span>添加本机账号到该云池</span>
          <span class="cloud-count">${selected.size}/${candidates.length}</span>
        </div>
        ${addArea}
        <div class="btn-row card-actions">
          <button class="primary" data-action="cloud-add-accounts"
                  ${actionAttrs(state, ACTION.cloudAddAccounts)}${candidates.length ? '' : ' disabled'}>
            添加到该云池${selected.size ? `（${selected.size} 个）` : ''}
          </button>
        </div>
      </div>
      ${note(
        '添加后这些「登录的账号」会移入该池的云端账号目录，由本机（该池主设备）统一续签并上传；' +
          '从云池删除会把该账号从当前池里移除，该池各设备下一轮 pong 的列表里不再有它并自动清理本地副本。',
      )}
    </div>`;
}

export const cloudView: ViewSpec = {
  id: 'cloud',
  label: '云端管理',
  title: '云端管理',
  desc: '主设备专属：管理本机作为主设备的云池的云端账号增删、审批从设备绑定申请、移除以拒绝其访问',

  head: (state) =>
    masterPools(state).length
      ? `<button class="ghost" data-action="cloud-refresh">刷新</button>`
      : '',

  body: (state) => {
    if (!state.pool) return note('正在读取云池状态…');
    const masters = masterPools(state);
    if (!masters.length) {
      return note(
        '云端管理仅对主设备池开放：只有上传创建云池（或本机是某池主设备）时才能在这里管理该池的云端账号与从设备。',
      );
    }
    const selected = selectedPool(state)!;
    const rows = [
      kv('池 UUID', mono(selected.uuid)),
      kv('主设备', esc(`${state.pool.deviceName} · ${state.pool.deviceId}`)),
      kv('服务地址', mono(selected.serverUrl)),
      kv('上次 ping', esc(formatMs(selected.lastSyncAt))),
    ];
    if (selected.note) rows.push(kv('最近结论', esc(selected.note)));

    const infoCard = `
      <div class="card">
        <div class="card-head">
          <span class="card-title">云池</span>
          ${tonePill('ok', '主设备')}
          <span class="card-head-spacer"></span>
          <span class="card-sub">只列出本机为主设备的池；从设备池不在这里展示</span>
        </div>
        ${kvList(rows)}
        <div class="btn-row card-actions">
          <button data-action="cloud-refresh">刷新数据</button>
          <button class="ghost" data-action="pool-sync" data-uuid="${esc(selected.uuid)}"
                  ${actionAttrs(state, ACTION.poolSync)}>立即 ping</button>
        </div>
      </div>`;

    return `${poolTabs(state, masters, selected)}${infoCard}${devicesCard(state)}${accountsCard(state, selected)}`;
  },
};
