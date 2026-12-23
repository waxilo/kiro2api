// 维护：出站运行时依赖 + 本地目录入口 + 退出应用。
//
// 分区依据是「会不会改变现有状态」：打开目录只读，放上边；
// 退出应用会打断正在使用的客户端，单独放进危险区并在按钮上标红，
// 而不是混在一排同款按钮里等人点错。
//
// 重置密钥曾经在这里，现在搬到了「协议接入」—— 它影响的是那一页给出的地址与密钥，
// 放在被影响的东西旁边，用户重新拿一份配置就不用跨分区跑。
//
// 出站运行时依赖也在这里：它是「应用装好之后补装的一次性组件」（Claude 上游的
// Electron sidecar，158MB 不进安装包），与目录、退出同属「应用自身的运维」。
import { esc, megabytes, percent } from '../../core/format';
import type { RevealTarget, SidecarStatus } from '../../core/types';
import { sidecarInstallLabel } from '../../state/actions';
import type { AppState } from '../../state/app-state';
import { ICON } from '../shared/icons';
import { kv, kvList, note, tonePill } from '../shared/render';
import type { ViewSpec } from './types';

function dirTile(label: string, path: string, target: RevealTarget): string {
  return `
    <button class="dir-tile" data-action="reveal" data-path="${target}" type="button">
      <span class="dir-icon">${ICON.folder}</span>
      <span class="dir-text">
        <span class="dir-label">${esc(label)}</span>
        <span class="dir-path">${esc(path)}</span>
      </span>
      <span class="dir-open">${ICON.open}</span>
    </button>`;
}

function sidecarPill(state: SidecarStatus): { tone: 'ok' | 'warn' | 'err'; label: string } {
  switch (state.state) {
    case 'installed':
      return { tone: 'ok', label: '已安装' };
    case 'needs-upgrade':
      return { tone: 'warn', label: '需要升级' };
    case 'broken':
      return { tone: 'err', label: '已损坏' };
    default:
      return { tone: 'warn', label: '未安装' };
  }
}

/**
 * Claude 出站依赖卡。
 *
 * claude-* 模型的上游请求必须经这个 Electron sidecar（上游按 TLS 传输指纹门控，
 * 只有 IDE 同款运行时能通过），所以它在装好之前 Claude 模型整体不可用 ——
 * 这张卡就是那条「启动时 toast 指过来的路」的落脚点，常驻而不是按需出现。
 *
 * 安装进度与更新页同款（`.progress` 条 + 阶段文案）；按钮常驻、安装中 disabled，
 * 避免「按钮凭空出现」。安装没有 pending 门控（分钟级下载不该把整页锁住），
 * 状态由 `sidecarInstalling` 承载。
 */
function sidecarCard(state: AppState): string {
  const sidecar = state.sidecar;
  if (!sidecar) return '';
  const pill = sidecarPill(sidecar);
  const installing = state.sidecarInstalling;
  const progress = state.sidecarProgress;

  const versionRows = [
    kv('期望版本', `<code>v${esc(sidecar.expectedVersion)}</code>`),
    sidecar.currentVersion
      ? kv('当前版本', `<code>v${esc(sidecar.currentVersion)}</code>`)
      : null,
    kv(
      '运行状态',
      sidecar.running && sidecar.port
        ? `运行中 <code>127.0.0.1:${sidecar.port}</code>`
        : '<span class="dim">未运行（首次 Claude 请求时自动拉起）</span>',
    ),
  ].filter((row): row is string => row !== null);

  const progressBlock =
    installing && progress
      ? `
        <div class="progress"><div class="progress-bar" style="width:${
          progress.percent === null ? 100 : percent(progress.percent, 100)
        }%${progress.percent === null ? ';opacity:.35' : ''}"></div></div>
        <div class="card-sub progress-caption">${esc(progress.stage)}${
          progress.percent === null ? '' : ` ${percent(progress.percent, 100)}%`
        }</div>`
      : '';

  return `
    <div class="card">
      <div class="card-head">
        <span class="card-title">出站运行时依赖</span>
        ${tonePill(pill.tone, pill.label)}
        <span class="card-head-spacer"></span>
      </div>
      ${kvList(versionRows)}
      ${progressBlock}
      <div class="btn-row card-actions">
        <button data-action="sidecar-install" ${installing ? 'disabled' : ''}>${
          installing ? '安装中…' : esc(sidecarInstallLabel(sidecar))
        }</button>
      </div>
      ${note(
        'claude 系模型的出站请求必须经由 Kiro IDE 同款 Electron 运行时转发（上游按传输层指纹门控），'
          + `因此需要额外下载约 ${megabytes(158 * 1048576)} MB 的运行时，不随应用安装包分发。未安装时其它模型不受影响。`,
      )}
    </div>`;
}

export const maintenanceView: ViewSpec = {
  id: 'maintenance',
  label: '维护',
  title: '维护',
  desc: '管理出站依赖、打开本地目录、退出应用',

  head: () => '',

  body: (state) => {
    const status = state.status;

    const directories = `
      <div class="card">
        <div class="card-head">
          <span class="card-title">本地目录</span>
          <span class="card-sub">点击在文件管理器中打开</span>
        </div>
        <div class="dir-grid">
          ${dirTile('配置目录', status?.configDir || '—', 'config')}
          ${dirTile('Kiro 凭据目录', '~/.aws/sso/cache', 'sso')}
          ${dirTile('诊断日志', status?.debugLogPath || '—', 'log')}
        </div>
      </div>`;

    const danger = `
      <div class="card card-danger">
        <div class="card-head">
          <span class="card-title">退出应用</span>
        </div>
        <div class="btn-row">
          <button class="danger" data-action="quit">退出应用</button>
        </div>
        ${note('退出会同时停止代理与出站依赖进程，正在使用它的客户端会立即断开。关闭窗口只是隐藏到托盘，代理继续服务。')}
      </div>`;

    return `${sidecarCard(state)}${directories}${danger}`;
  },
};
