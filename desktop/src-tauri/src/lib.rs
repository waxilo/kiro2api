//! kiro2api 应用装配：插件、状态、命令注册、托盘常驻。

use std::path::Path;
use std::sync::OnceLock;

use tauri::{AppHandle, Manager};

mod diag;
mod paths;
mod prefs;
mod proc_guard;
mod protocol_guard;
mod settings;
mod tray;
mod updater_accel;
mod window;
mod workbuddy;
mod codex;
mod codex_restart;
mod trae;

mod accounts;
mod kiro;
mod pool;
mod request_log;
mod routing;

use kiro::KiroProxyState;
use window::MAIN_WINDOW;

/// 全局 AppHandle：后台线程（凭据刷新循环）需要它向前端广播事件。
/// 在 `setup` 里写入一次，之后只读。
pub(crate) static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// 在系统文件管理器里定位某个文件或目录。
pub(crate) fn reveal_in_file_manager(target: &Path) -> Result<(), String> {
    if !target.exists() {
        return Err(format!("路径不存在: {}", target.display()));
    }
    let is_dir = target.is_dir();

    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer");
        // 目录直接打开；文件用 /select, 定位高亮（参数必须写成 `/select,<path>` 单参数形式）
        if is_dir {
            cmd.arg(target);
        } else {
            cmd.arg(format!("/select,{}", target.display()));
        }
        proc_guard::suppress_console_window(&mut cmd);
        cmd.spawn()
            .map_err(|e| format!("打开文件管理器失败: {e}"))?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if !is_dir {
            cmd.arg("-R");
        }
        cmd.arg(target);
        cmd.spawn()
            .map_err(|e| format!("打开访达失败: {e}"))?;
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = is_dir;
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("打开文件管理器失败: {e}"))?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("当前平台不支持打开文件管理器".to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例必须是第一个插件：它要在窗口与其它插件建立之前判定本进程是否「重复启动」。
        // 重复启动时第二个进程在这里就把命令行交出去并自行退出，不会走到窗口创建。
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            window::show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(KiroProxyState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let _ = APP_HANDLE.set(handle.clone());

            // 运行期默认值（思考级别 / 上下文大小）必须在任何请求进来之前就位：
            // 代理线程与 Codex 目录都从这里取值，晚一步就会拿到内置默认。
            settings::init_from_config(&prefs::load_config());

            // 本地更新清单代理：解决国内直连 GitHub 超时
            updater_accel::start_manifest_proxy();

            // 自绘标题栏的收尾：Windows 上装窗口过程钩子恢复 Win11 贴靠布局。
            // 必须在这里做 —— 配置里的窗口在本闭包之前就已建好，此时才有句柄。
            window::setup_self_drawn_titlebar(&handle);

            // 托盘失败不致命：应用照常可用，只是关窗后无处唤回，因此只告警。
            if let Err(error) = tray::setup_tray(&handle) {
                eprintln!("[tray] 托盘初始化失败: {error}");
            }

            // 模型列表与额度缓存的后台刷新：它是「让界面上的旧值变成新值」，不是「让代理跑起来」。
            kiro::spawn_startup_refresh();
            // 云池：先把旧版单池配置与旧云端账号目录布局迁移到多池结构，再启动保活 / 同步
            // （账号扫描与续签判断都依赖迁移后的目录布局）。
            pool::init();
            // 账号保活：未选中的账号也要续，否则放久了 refreshToken 过期就得重新登录。
            // 与代理是否运行无关（代理循环只覆盖「正在用的那一个」）。
            accounts::spawn_keepalive();
            // 全账号积分快照：每 5 分钟刷新一次，供调度器「新会话选积分最多」判断。
            routing::spawn_usage_refresh_loop();
            // 云池同步：只有绑定了云池的机器才真正发请求（未绑定时空转）。
            pool::spawn_sync_loop();
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            kiro::k2a_status,
            accounts::k2a_accounts_list,
            accounts::k2a_account_select,
            accounts::k2a_usage_mode_set,
            accounts::k2a_accounts_reorder,
            accounts::k2a_account_identify,
            accounts::k2a_account_remove,
            pool::k2a_pool_status,
            pool::k2a_pool_upload,
            pool::k2a_pool_bind,
            pool::k2a_pool_unbind,
            pool::k2a_pool_sync,
            pool::k2a_pool_devices,
            pool::k2a_pool_approve_device,
            pool::k2a_pool_remove_device,
            pool::k2a_pool_set_remark,
            pool::k2a_pool_add_items,
            pool::k2a_pool_contribute_items,
            kiro::k2a_models,
            kiro::k2a_access,
            kiro::k2a_start,
            kiro::k2a_stop,
            kiro::k2a_sync_models,
            kiro::k2a_cached_usage,
            kiro::k2a_set_port,
            kiro::k2a_copy_access,
            kiro::k2a_copy_text,
            kiro::k2a_reset_key,
            kiro::k2a_usage,
            kiro::k2a_refresh_token,
            request_log::k2a_request_log,
            kiro::k2a_reveal,
            kiro::k2a_sidecar_status,
            kiro::k2a_sidecar_install,
            kiro::k2a_login_start,
            kiro::k2a_login_cancel,
            kiro::k2a_login_reopen,
            kiro::k2a_login_sites,
            workbuddy::k2a_workbuddy_import,
            workbuddy::k2a_workbuddy_list,
            workbuddy::k2a_workbuddy_remove,
            workbuddy::k2a_workbuddy_clear,
            codex::k2a_codex_import,
            codex::k2a_codex_list,
            codex::k2a_codex_remove,
            codex_restart::k2a_codex_restart,
            trae::k2a_trae_scan,
            trae::k2a_trae_apply,
            trae::k2a_trae_remove,
            updater_accel::k2a_update_source_get,
            updater_accel::k2a_update_source_set,
            updater_accel::k2a_auto_update_get,
            updater_accel::k2a_auto_update_set,
            settings::k2a_preferences_get,
            settings::k2a_set_default_effort,
            settings::k2a_set_context_window,
            window::k2a_snap_rect,
            window::k2a_diag,
            window::k2a_quit_app,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // 关闭主窗口不退出：隐藏到托盘，代理继续服务；真正退出走托盘菜单或前端「退出」。
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } => {
                if label == MAIN_WINDOW {
                    api.prevent_close();
                    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
                        let _ = window.hide();
                    }
                }
            }
            // macOS 点 Dock 图标走 Reopen（系统不会给第二个进程）
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => window::show_main_window(app),
            tauri::RunEvent::Exit => {
                eprintln!("[app] 退出，正在停止代理");
                let state = app.state::<KiroProxyState>();
                let _ = kiro::stop_proxy(&state);
                // Electron sidecar 是我们的子进程，必须显式终止（不留孤儿进程）
                kiro::sidecar::shutdown();
            }
            _ => {}
        })
}
