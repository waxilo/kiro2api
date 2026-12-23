// 分区注册表。
//
// 类型写成 `Record<ViewId, ViewSpec>` 而不是数组或松散对象：新增一个 ViewId 却忘了实现视图、
// 或者视图对象的 id 与键不一致，都会在编译期报错。运行时「点了导航什么都没发生」
// 这类问题在桌面应用里特别难查（没有 devtools 的话连 console 都看不到），
// 交给类型系统最划算。
//
// 八个分区：概览 / 账号 / 云池 / 云端管理 / 协议接入 / 三方接入 / 应用更新 / 维护。
// 「云端管理」仅主设备在导航里可见（见 `ui/shell/rail.ts` 的 visible 条件）。
// 「可用模型」「账户额度」不在这里 —— 它们是概览页点开的弹窗，见 `ui/modals`。
import type { ViewId } from '../../state/app-state';
import { accountsView } from './accounts';
import { cloudView } from './cloud';
import { endpointsView } from './endpoints';
import { maintenanceView } from './maintenance';
import { overviewView } from './overview';
import { poolView } from './pool';
import { thirdpartyView } from './thirdparty';
import { updatesView } from './updates';
import type { ViewSpec } from './types';

export const VIEWS: Record<ViewId, ViewSpec> = {
  overview: overviewView,
  accounts: accountsView,
  pool: poolView,
  cloud: cloudView,
  endpoints: endpointsView,
  thirdparty: thirdpartyView,
  updates: updatesView,
  maintenance: maintenanceView,
};

export type { ViewSpec };
