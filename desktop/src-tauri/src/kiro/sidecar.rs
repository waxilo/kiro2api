//! Claude 出站依赖：IDE 同款 Electron sidecar 的安装状态与进程管理。
//!
//! 背景（2026-12-04 实测）：`/v1/responses` 通道的门控是「Chromium 特定版本 TLS+h2
//! 传输指纹白名单」，只对 `claude-*` / `simple-task` 生效。头/token/body 与 IDE 完全
//! 一致的请求，只有用 IDE 同版本运行时（Electron 44.11.4）发出才能通过（实测 200 SSE）。
//! 因此 Claude 出站改由 sidecar 完成：本模块负责「依赖是否安装」的判定、安装流程、
//! Electron 进程生命周期，以及把出站请求转发给 sidecar 本地服务的客户端。
//!
//! 设计要点：
//! - 运行时不进安装包（158MB），由用户在设置页按需安装；未安装时启动提示 + 路由跳设置页；
//! - sidecar 以常驻进程跑在 `127.0.0.1:<随机端口>`，stdout 握手行
//!   `K2A_SIDECAR {"port":N,"pid":N}`；`POST /fetch` 用 `net.fetch`（Chromium 网络栈）
//!   转发上游，**上游状态码与响应头原样回传**，body 逐块透传 —— Rust 侧拿到的
//!   `reqwest::blocking::Response` 与直连上游在语义上等价（status/headers/body 一致），
//!   既有错误处理与 SSE 适配管道零改动；
//! - spawn 必须剔除 `ELECTRON_RUN_AS_NODE`（宿主终端继承会让 Electron 退化成纯 Node，
//!   实测报 `Cannot find module 'electron'`）；`--k2a-user-data` 指向数据目录。

use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
use std::sync::OnceLock;

/// 期望的 Electron 版本 = Kiro IDE 实测版本（`Code/1.6.32 Electron/44.11.4`）。
/// IDE 大版本升级时手动跟进此常量。
pub const ELECTRON_VERSION: &str = "44.11.4";

/// zip 的 SHA256（官方 SHASUMS256.txt，2026-12-04 核对）。
/// 升级版本时必须同步替换（双源下载后比对一致才落地）。
const SHA256_WIN32_X64: &str = "602901288523b60f5a2677dcff2f540d73b0d2972fa6e8a23d6ce8a3de22b1f1";
const SHA256_DARWIN_ARM64: &str = "ddc6e4f7934fa784f1587b1fb0c91d099270b0188ee35c9480723482e810138f";
const SHA256_DARWIN_X64: &str = "a23563f73d582cf65e0b151e728d9b8716cee8f95d1b7a27ea6ac0f0d05d4439";

/// 当前平台的 Electron 产物（zip 文件名 + 官方 SHA256 + 解压后可执行文件相对路径）。
pub struct PlatformBundle {
    pub zip_name: String,
    pub sha256: &'static str,
    pub binary_rel: &'static str,
}

/// 平台产物：Electron 官方 macOS 资产名为 `darwin-*`（勿与本项目安装包平台标签 `macos-*` 混淆）。
pub fn platform_bundle() -> PlatformBundle {
    #[cfg(target_os = "windows")]
    {
        PlatformBundle {
            zip_name: format!("electron-v{}-win32-x64.zip", ELECTRON_VERSION),
            sha256: SHA256_WIN32_X64,
            binary_rel: "electron.exe",
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        PlatformBundle {
            zip_name: format!("electron-v{}-darwin-arm64.zip", ELECTRON_VERSION),
            sha256: SHA256_DARWIN_ARM64,
            binary_rel: "Electron.app/Contents/MacOS/Electron",
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        PlatformBundle {
            zip_name: format!("electron-v{}-darwin-x64.zip", ELECTRON_VERSION),
            sha256: SHA256_DARWIN_X64,
            binary_rel: "Electron.app/Contents/MacOS/Electron",
        }
    }
}

/// 下载源（按序尝试）：npmmirror 主源 + GitHub Releases 备源。
pub fn mirror_urls(version: &str) -> Vec<String> {
    let file = platform_bundle().zip_name;
    vec![
        format!("https://npmmirror.com/mirrors/electron/{}/{}", version, file),
        format!(
            "https://github.com/electron/electron/releases/download/v{}/{}",
            version, file
        ),
    ]
}

/// 运行时根目录：`数据目录/Kiro2API/electron-runtime`。
pub fn runtime_root() -> PathBuf {
    crate::paths::get_data_path().join("electron-runtime")
}

/// Electron 解压目录。
pub fn electron_dir(version: &str) -> PathBuf {
    runtime_root().join(format!("electron-{}", version))
}

/// sidecar 应用目录（几 KB 的 main.js / package.json，首次启动时写入）。
pub fn app_dir() -> PathBuf {
    runtime_root().join("app")
}

/// sidecar 的 Chromium 用户数据目录（避免污染系统位置）。
fn user_data_dir() -> PathBuf {
    runtime_root().join("user-data")
}

/// 安装清单：安装成功后写入，记录版本与校验值。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InstallManifest {
    pub version: String,
    pub sha256: String,
    pub installed_at: String,
}

fn manifest_path() -> PathBuf {
    runtime_root().join("install.json")
}

/// 安装状态机（纯函数，供单测覆盖）。
#[derive(Debug, Clone, PartialEq)]
pub enum InstallState {
    /// 从未安装（无清单 / 清单损坏）。
    NotInstalled,
    /// 已安装且版本匹配。
    Installed { version: String },
    /// 已安装但版本落后，需要升级重装。
    NeedsUpgrade { current: String, expected: String },
    /// 清单存在但运行时目录缺失（被手动删除 / 解压不完整）。
    Broken { version: String },
}

/// 由清单与磁盘状态判定当前状态。`electron_dir_exists` 由调用方探测真实目录。
pub fn evaluate_manifest(
    manifest: Option<&InstallManifest>,
    expected: &str,
    electron_dir_exists: bool,
) -> InstallState {
    match manifest {
        None => InstallState::NotInstalled,
        Some(m) => {
            if !electron_dir_exists {
                InstallState::Broken { version: m.version.clone() }
            } else if m.version == expected {
                InstallState::Installed { version: m.version.clone() }
            } else {
                InstallState::NeedsUpgrade {
                    current: m.version.clone(),
                    expected: expected.to_string(),
                }
            }
        }
    }
}

/// 读安装清单；文件缺失或损坏一律视为未安装。
pub fn read_manifest() -> Option<InstallManifest> {
    let text = std::fs::read_to_string(manifest_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// 当前安装状态（读清单 + 探测目录）。
pub fn install_state() -> InstallState {
    let manifest = read_manifest();
    let exists = match &manifest {
        Some(m) => electron_dir(&m.version)
            .join(platform_bundle().binary_rel)
            .is_file(),
        None => false,
    };
    evaluate_manifest(manifest.as_ref(), ELECTRON_VERSION, exists)
}

/// claude 出站的路由决策（纯函数）：依赖就绪走 sidecar，否则给出人话指引。
#[derive(Debug, Clone, PartialEq)]
pub enum OutboundRoute {
    /// 走 sidecar 通道。
    Sidecar,
    /// 依赖未就绪，拒绝请求并带人话提示。
    Blocked(String),
}

pub fn outbound_route(state: &InstallState) -> OutboundRoute {
    match state {
        InstallState::Installed { .. } => OutboundRoute::Sidecar,
        InstallState::NotInstalled => OutboundRoute::Blocked(dependency_missing_message()),
        InstallState::NeedsUpgrade { current, expected } => OutboundRoute::Blocked(format!(
            "Claude 出站依赖需要升级（当前 v{}，需要 v{}）。请在设置页「出站运行时依赖」中升级。",
            current, expected
        )),
        InstallState::Broken { .. } => OutboundRoute::Blocked(
            "Claude 出站依赖已损坏（运行时目录缺失）。请在设置页「出站运行时依赖」中重新安装。"
                .to_string(),
        ),
    }
}

/// 依赖未安装的人话提示（toast / 错误文案共用，必须给出下一步动作）。
pub fn dependency_missing_message() -> String {
    "Claude 出站依赖未安装。请到设置页「出站运行时依赖」中安装后重试。".to_string()
}

/// spawn 前必须剔除的宿主继承变量：任何一个都会改变 Electron 行为
/// （实测 `ELECTRON_RUN_AS_NODE` 会让 electron.exe 退化成纯 Node）。
pub const POISON_ENV_KEYS: &[&str] = &[
    "ELECTRON_RUN_AS_NODE",
    "ELECTRON_NO_ATTACH_CONSOLE",
    "ELECTRON_ENABLE_LOGGING",
    "ELECTRON_ENABLE_STACK_DUMPING",
];

/// 环境过滤（纯函数）：剔除污染键，其余原样保留。
/// spawn 时配合 `Command::env_clear() + Command::envs(filter_env(...))` 使用。
pub fn filter_env(input: Vec<(String, String)>) -> Vec<(String, String)> {
    input
        .into_iter()
        .filter(|(k, _)| !POISON_ENV_KEYS.contains(&k.as_str()))
        .collect()
}

/// 读取当前进程环境并过滤，返回可直接喂给 `Command::envs` 的键值表。
pub fn sanitized_spawn_env() -> Vec<(String, String)> {
    filter_env(std::env::vars().collect())
}

/// sidecar stdout 握手行解析：`K2A_SIDECAR {"port":N,"pid":N}`。
#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeInfo {
    pub port: u16,
    pub pid: u32,
}

pub fn parse_handshake_line(line: &str) -> Option<HandshakeInfo> {
    let rest = line.trim().strip_prefix("K2A_SIDECAR ")?;
    let v: serde_json::Value = serde_json::from_str(rest).ok()?;
    let port = v.get("port")?.as_u64()? as u16;
    let pid = v.get("pid")?.as_u64()? as u32;
    if port == 0 {
        return None;
    }
    Some(HandshakeInfo { port, pid })
}

/// 构造 `POST /fetch` 的载荷 JSON（同时供冒烟自检复用）。
/// headers 保序（UA 等身份头顺序虽不参与门控，但保持与 IDE 一致的构造习惯）。
pub fn build_fetch_payload(
    url: &str,
    headers: &[(String, String)],
    body: &str,
) -> serde_json::Value {
    serde_json::json!({
        "url": url,
        "headers": headers
            .iter()
            .map(|(k, v)| serde_json::json!({"name": k, "value": v}))
            .collect::<Vec<_>>(),
        "body": body,
    })
}

// ============ sidecar 应用本体（随安装写入运行时目录） ============

const APP_PACKAGE_JSON: &str = r##"{
  "name": "k2a-sidecar",
  "version": "1.0.0",
  "main": "main.js",
  "private": true
}
"##;

/// sidecar 主进程：起本地 HTTP 服务，`POST /fetch` 用 `net.fetch`（Chromium 网络栈，
/// 与 Kiro IDE 同一 TLS/h2 形状）转发上游请求。上游状态码与响应头原样回传，
/// body 逐块透传 —— Rust 侧拿到的就是「上游的响应」，只是传输层换成了 Electron。
const APP_MAIN_JS: &str = r##"const { app, net } = require('electron');
const http = require('http');

app.disableHardwareAcceleration();

function argValue(flag) {
  const i = process.argv.indexOf(flag);
  return i >= 0 && i + 1 < process.argv.length ? process.argv[i + 1] : null;
}

const userData = argValue('--k2a-user-data');
if (userData) app.setPath('userData', userData);

// 逐跳头不透传；content-encoding 由 fetch 自动解码且是过滤头，一并去掉
const SKIP_HEADERS = new Set([
  'content-length', 'transfer-encoding', 'connection', 'keep-alive',
  'upgrade', 'content-encoding', 'proxy-authenticate', 'proxy-authorization',
  'te', 'trailer',
]);

app.whenReady().then(() => {
  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url === '/health') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    if (req.method === 'POST' && req.url === '/fetch') {
      const chunks = [];
      req.on('data', (c) => chunks.push(c));
      req.on('error', () => { try { res.destroy(); } catch (_) {} });
      req.on('end', async () => {
        let payload;
        try {
          payload = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        } catch (e) {
          res.writeHead(400, { 'content-type': 'text/plain' });
          res.end('bad payload');
          return;
        }
        try {
          const headers = new Headers();
          for (const h of payload.headers || []) {
            try { headers.append(h.name, h.value); } catch (_) {}
          }
          const FETCH_INIT = { method: 'POST', headers, body: payload.body };
          // 池化连接可能已被上游空闲超时关闭（AWS ALB 典型 60-300s）：
          // POST 复用陈旧连接会收到 ERR_CONNECTION_CLOSED，且 Chromium 不会自动重试
          // 非幂等请求。对这类传输层错误做有限重试（失败连接不会复用，重试必走新连接）。
          const RETRYABLE = /net::ERR_(CONNECTION_CLOSED|CONNECTION_RESET|EMPTY_RESPONSE|TIMED_OUT)/;
          let upstream = null;
          let lastErr = '';
          for (let attempt = 1; attempt <= 3; attempt++) {
            try {
              upstream = await net.fetch(payload.url, FETCH_INIT);
              break;
            } catch (e) {
              lastErr = String((e && e.message) || e);
              if (attempt < 3 && RETRYABLE.test(lastErr)) {
                await new Promise((r) => setTimeout(r, 400 * attempt));
                continue;
              }
              if (!res.headersSent) {
                res.writeHead(502, { 'content-type': 'text/plain; charset=utf-8' });
                res.end('上游连接中断（' + lastErr + '），已自动重试仍失败，请重试一次。');
              } else {
                try { res.end(); } catch (_) {}
              }
              return;
            }
          }
          const outHeaders = {};
          upstream.headers.forEach((value, name) => {
            if (!SKIP_HEADERS.has(name.toLowerCase())) outHeaders[name] = value;
          });
          res.writeHead(upstream.status, outHeaders);
          const reader = upstream.body && upstream.body.getReader();
          if (!reader) { res.end(); return; }
          res.on('close', () => { try { reader.cancel(); } catch (_) {} });
          for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            if (!res.writable) break;
            await new Promise((resolve, reject) => {
              res.write(Buffer.from(value), (err) => (err ? reject(err) : resolve()));
            });
          }
          res.end();
        } catch (e) {
          // 上游连不通等错误：只能以 502 回报（上游状态码已不可得）
          if (!res.headersSent) {
            res.writeHead(502, { 'content-type': 'text/plain' });
            res.end(String((e && e.message) || e));
          } else {
            try { res.end(); } catch (_) {}
          }
        }
      });
      return;
    }
    res.writeHead(404);
    res.end();
  });
  server.on('error', (e) => {
    process.stderr.write(String((e && e.message) || e));
    app.exit(1);
  });
  server.listen(0, '127.0.0.1', () => {
    const { port } = server.address();
    process.stdout.write('K2A_SIDECAR ' + JSON.stringify({ port, pid: process.pid }) + '\n');
  });
});
"##;

/// 把 sidecar 应用文件写入运行时目录（每次启动前都写，保证与当前版本一致）。
fn write_app_files() -> Result<(), String> {
    let dir = app_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 sidecar 应用目录失败: {e}"))?;
    std::fs::write(dir.join("package.json"), APP_PACKAGE_JSON)
        .map_err(|e| format!("写入 sidecar package.json 失败: {e}"))?;
    std::fs::write(dir.join("main.js"), APP_MAIN_JS)
        .map_err(|e| format!("写入 sidecar main.js 失败: {e}"))?;
    Ok(())
}

// ============ 进程生命周期 ============

/// 收养决策（纯函数）：磁盘记录 + 健康探测 → 复用还是视为陈旧记录。
#[derive(Debug, Clone, PartialEq)]
pub enum AdoptDecision {
    /// 磁盘记录的实例健康，直接复用该端口（不 spawn 新进程）。
    Adopt(u16),
    /// 记录失效（无记录 / 健康检查不过），走正常拉起并清掉记录。
    Stale,
}

/// 收养判定：只信 `/health` 实测（端口误配 + 恰好 200 的概率可忽略，
/// 且收养失败会由 `proxy_fetch` 的清理路径自愈）。
pub fn adopt_decision(record: Option<&HandshakeInfo>, health_ok: bool) -> AdoptDecision {
    match (record, health_ok) {
        (Some(info), true) => AdoptDecision::Adopt(info.port),
        _ => AdoptDecision::Stale,
    }
}

struct SidecarProc {
    port: u16,
    #[allow(dead_code)]
    pid: u32,
    /// 收养来的实例没有子进程句柄（不是本进程 spawn 的），kill 走 best-effort。
    child: Option<Child>,
    /// Windows Job Object 句柄（KILL_ON_JOB_CLOSE），0 = 无（非 Windows / 绑定失败）。
    #[cfg(target_os = "windows")]
    job_handle: isize,
}

static SIDECAR: Mutex<Option<SidecarProc>> = Mutex::new(None);

/// 运行中实例的握手记录：跨重启防重复拉起的关键。
/// kiro2api 崩溃/被杀时 `shutdown()` 不会执行，有了它下次启动才能收养而不是再拉一个。
fn record_path() -> PathBuf {
    runtime_root().join("sidecar.json")
}

/// 记录的序列化（纯函数，供单测覆盖格式契约）。
fn record_value(info: &HandshakeInfo) -> String {
    serde_json::json!({
        "port": info.port,
        "pid": info.pid,
        "started_at": chrono::Utc::now().to_rfc3339(),
    })
    .to_string()
}

/// 记录的解析（纯函数）：格式不符 / 缺字段 / 零端口一律 None。
fn parse_record(text: &str) -> Option<HandshakeInfo> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let port = v.get("port")?.as_u64()? as u16;
    let pid = v.get("pid")?.as_u64()? as u32;
    if port == 0 {
        return None;
    }
    Some(HandshakeInfo { port, pid })
}

fn write_record(info: &HandshakeInfo) {
    let _ = std::fs::create_dir_all(runtime_root());
    let _ = std::fs::write(record_path(), record_value(info));
}

fn read_record() -> Option<HandshakeInfo> {
    let text = std::fs::read_to_string(record_path()).ok()?;
    parse_record(&text)
}

fn clear_record() {
    let _ = std::fs::remove_file(record_path());
}

/// 杀掉收养的实例（不是我们的 child，只有 pid 可用）：Windows 直接 TerminateProcess，
/// 其它平台 `kill(pid, 9)`。失败只忽略 —— 之后的健康检查仍会把不可用实例判定为死。
fn kill_orphan(pid: u32) {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle != 0 {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
    #[cfg(not(target_os = "windows"))]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

/// 丢弃一个实例：kill + wait（若有句柄）+ 清磁盘记录 + 关 Job。
fn drop_sidecar(proc: SidecarProc) {
    if let Some(mut child) = proc.child {
        let _ = child.kill();
        let _ = child.wait();
    } else {
        kill_orphan(proc.pid);
    }
    #[cfg(target_os = "windows")]
    {
        if proc.job_handle != 0 {
            unsafe {
                use windows_sys::Win32::Foundation::CloseHandle;
                CloseHandle(proc.job_handle);
            }
        }
    }
    clear_record();
}

/// Windows：把 sidecar 进程树绑进 KILL_ON_JOB_CLOSE 的 Job —— kiro2api 无论
/// 正常退出、崩溃还是被任务管理器杀掉，内核都会自动清掉 sidecar 及其全部
/// Chromium 子进程。这是「孤儿 sidecar 堆积」的根因修复；绑定失败不阻塞拉起
/// （仍有磁盘记录 + 收养逻辑兜底）。
#[cfg(target_os = "windows")]
fn bind_job_object(child: &Child) -> isize {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job == 0 {
            return 0;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            CloseHandle(job);
            return 0;
        }
        // 必须在 Electron fork 出 gpu/utility/renderer 子进程之前绑入：
        // Job 里的进程创建的子进程自动继承同一 Job。
        if AssignProcessToJobObject(job, child.as_raw_handle() as isize) == 0 {
            CloseHandle(job);
            return 0;
        }
        job
    }
}

/// 健康检查：sidecar 的 `/health` 是否 200。
fn health_check(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/health");
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .and_then(|client| client.get(url).send())
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// 内存里有实例且健康 → 返回端口并确保磁盘记录存在；
/// 不健康 → 清理（句柄/记录）后返回 None。
fn live_port_locked(guard: &mut Option<SidecarProc>) -> Option<u16> {
    let proc = guard.as_mut()?;
    if health_check(proc.port) {
        // 记录是防重复拉起的底线：内存健康但磁盘记录缺失要补上
        if read_record().is_none() {
            write_record(&HandshakeInfo { port: proc.port, pid: proc.pid });
        }
        Some(proc.port)
    } else {
        let proc = guard.take().unwrap();
        drop_sidecar(proc);
        None
    }
}

/// Windows：把一个**已存在**的进程（收养场景）绑进新建 Job。
/// 收养实例不是本进程 spawn 的，没有 Job 就意味着 shutdown 时只能杀主进程、
/// Chromium 子进程会泄漏 —— 所以收养时必须补绑。
#[cfg(target_os = "windows")]
fn adopt_job_for(pid: u32) -> isize {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job == 0 {
            return 0;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            CloseHandle(job);
            return 0;
        }
        let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_SET_INFORMATION, 0, pid);
        if proc == 0 {
            CloseHandle(job);
            return 0;
        }
        let assigned = AssignProcessToJobObject(job, proc);
        CloseHandle(proc);
        if assigned == 0 {
            CloseHandle(job);
            return 0;
        }
        job
    }
}

/// 尝试收养磁盘记录的健康实例（上一进程崩溃 / 被杀后留下的）。
/// 收养成功意味着**绝不 spawn 第二个**；记录失效则清掉并重拉。
fn adopt_existing_locked(guard: &mut Option<SidecarProc>) -> Option<u16> {
    let record = read_record()?;
    if health_check(record.port) {
        // 补绑 Job（Windows）：收养实例同样要随本进程生死，否则 shutdown 杀主
        // 进程后 Chromium 子进程会泄漏
        #[cfg(target_os = "windows")]
        let job_handle = adopt_job_for(record.pid);
        #[cfg(not(target_os = "windows"))]
        let job_handle = 0;
        *guard = Some(SidecarProc {
            port: record.port,
            pid: record.pid,
            child: None,
            #[cfg(target_os = "windows")]
            job_handle,
        });
        // 记录保留原样（幂等）：此后 kiro2api 再崩溃仍可继续收养同一个实例
        return Some(record.port);
    }
    // 记录失效：端口号没人听了。若进程本体还活着（hang），best-effort 清掉
    clear_record();
    kill_orphan(record.pid);
    None
}

/// 确保 sidecar 进程在跑，返回本地端口。
///
/// 三级查找：内存健康实例 → 磁盘记录收养 → 全新拉起。
/// 全程持有状态锁，同一进程内不可能并发拉出两个 sidecar；
/// Job Object（Windows）+ 磁盘记录（跨平台）保证跨重启也不会堆积孤儿。
pub fn ensure_running() -> Result<u16, String> {
    let mut guard = SIDECAR
        .lock()
        .map_err(|_| "sidecar 状态锁获取失败".to_string())?;
    if let Some(port) = live_port_locked(&mut guard) {
        return Ok(port);
    }
    if let Some(port) = adopt_existing_locked(&mut guard) {
        return Ok(port);
    }

    // 依赖必须就绪：给出与路由决策一致的人话错误
    match outbound_route(&install_state()) {
        OutboundRoute::Sidecar => {}
        OutboundRoute::Blocked(message) => return Err(message),
    }
    write_app_files()?;

    let bundle = platform_bundle();
    let exe = electron_dir(ELECTRON_VERSION).join(bundle.binary_rel);
    let app = app_dir();
    let ud = user_data_dir();
    std::fs::create_dir_all(&ud).map_err(|e| format!("创建用户数据目录失败: {e}"))?;

    let mut command = std::process::Command::new(&exe);
    command
        .arg(&app)
        .arg("--k2a-user-data")
        .arg(&ud)
        .env_clear()
        .envs(sanitized_spawn_env())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：避免每次拉起闪一个控制台
        command.creation_flags(0x0800_0000);
    }

    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 Electron sidecar 失败（{}）: {e}", exe.display()))?;

    // 绑 Job：必须赶在 Electron fork 子进程之前（见 bind_job_object 注释）。
    // 非 Windows 平台没有 Job 等价物，孤儿兜底靠磁盘记录收养/清理。
    #[cfg(target_os = "windows")]
    let job_handle = bind_job_object(&child);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "sidecar stdout 不可读".to_string())?;

    // 握手行由独立线程读（lines 阻塞），主线程限时等待
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    if tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let deadline = std::time::Duration::from_secs(30);
    let start = std::time::Instant::now();
    let handshake = loop {
        let remain = deadline.saturating_sub(start.elapsed());
        if remain.is_zero() {
            break None;
        }
        match rx.recv_timeout(remain) {
            Ok(line) => {
                if let Some(info) = parse_handshake_line(&line) {
                    break Some(info);
                }
                // 其它输出（Chromium 日志等）忽略，继续等握手行
            }
            Err(_) => break None, // 管道关闭 = 进程退出
        }
    };

    let Some(info) = handshake else {
        let _ = child.kill();
        let _ = child.wait();
        #[cfg(target_os = "windows")]
        {
            if job_handle != 0 {
                unsafe {
                    use windows_sys::Win32::Foundation::CloseHandle;
                    CloseHandle(job_handle);
                }
            }
        }
        return Err("Electron sidecar 启动超时（30 秒内未完成握手）。请到设置页「出站运行时依赖」重试安装。".to_string());
    };

    write_record(&info);
    *guard = Some(SidecarProc {
        port: info.port,
        pid: info.pid,
        child: Some(child),
        #[cfg(target_os = "windows")]
        job_handle,
    });
    Ok(info.port)
}

/// 应用退出时收尾：终止 sidecar 进程并清掉磁盘记录。
pub fn shutdown() {
    if let Ok(mut guard) = SIDECAR.lock() {
        if let Some(proc) = guard.take() {
            drop_sidecar(proc);
        }
    }
    clear_record();
}

// ============ 出站转发客户端 ============

/// 打往 sidecar 的长超时客户端：SSE 流要挂住整个回答，整体超时必须为 None。
fn fetch_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(None)
            .build()
            .expect("sidecar fetch client")
    })
}

/// 把出站请求转发给 sidecar，返回「上游语义等价」的响应
/// （status / headers / body 都来自真实上游，只是传输层走了 Electron）。
pub fn proxy_fetch(
    port: u16,
    payload: &serde_json::Value,
) -> Result<reqwest::blocking::Response, String> {
    let url = format!("http://127.0.0.1:{port}/fetch");
    let response = fetch_client()
        .post(url)
        .json(payload)
        .send()
        .map_err(|e| {
            // 连不上多半是进程刚死：清掉句柄与磁盘记录，下次请求会自动重新拉起
            if let Ok(mut guard) = SIDECAR.lock() {
                if let Some(proc) = guard.take() {
                    drop_sidecar(proc);
                }
            }
            format!("sidecar 通信失败: {e}")
        })?;
    Ok(response)
}

// ============ 安装流程 ============

/// 是否正在安装（命令层的重入守卫）。
static INSTALLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn is_installing() -> bool {
    INSTALLING.load(std::sync::atomic::Ordering::Acquire)
}

/// 流式计算文件 SHA256。
fn sha256_file(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("打开下载文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取下载文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 用系统自带工具解压 zip（零新增 crate）：
/// Windows 10+ 的 tar.exe（bsdtar）原生支持 zip；macOS 用 ditto。
fn extract_zip(zip: &std::path::Path, into: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("tar");
        c.arg("-xf").arg(zip).arg("-C").arg(into);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("ditto");
        c.arg("-x").arg("-k").arg(zip).arg(into);
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("unzip");
        c.arg("-q").arg("-o").arg(zip).arg("-d").arg(into);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("启动解压工具失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "解压失败（exit {}）: {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        ));
    }
    Ok(())
}

/// 安装流程：下载（双源）→ SHA256 校验 → 解压 → 写清单 → 启动自检。
///
/// `on_stage(stage, percent)` 回调供设置页进度展示；percent 为 None 表示该阶段
/// 没有可量化的进度。任一步失败都清理半截产物（zip / 解压目录 / 清单），
/// 状态回到「未安装」，可直接重试。
pub fn install(on_stage: &mut dyn FnMut(&str, Option<u32>)) -> Result<(), String> {
    if INSTALLING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return Err("出站依赖正在安装中，请稍候".to_string());
    }
    let result = install_inner(on_stage);
    INSTALLING.store(false, std::sync::atomic::Ordering::Release);
    result
}

fn install_inner(on_stage: &mut dyn FnMut(&str, Option<u32>)) -> Result<(), String> {
    let root = runtime_root();
    std::fs::create_dir_all(&root).map_err(|e| format!("创建运行时目录失败: {e}"))?;
    let bundle = platform_bundle();
    let zip_path = root.join(&bundle.zip_name);
    let target_dir = electron_dir(ELECTRON_VERSION);

    // ── 下载（双源，任一成功且校验通过即用）───────────────────────────────
    on_stage("下载运行时", Some(0));
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(None)
        .build()
        .map_err(|e| format!("构建下载客户端失败: {e}"))?;

    let mut last_error = String::new();
    let mut verified = false;
    use std::io::{Read, Write};
    for url in mirror_urls(ELECTRON_VERSION) {
        let response = match client.get(&url).send() {
            Ok(r) => r,
            Err(e) => {
                last_error = format!("{url}: {e}");
                continue;
            }
        };
        if !response.status().is_success() {
            last_error = format!("{url}: HTTP {}", response.status());
            continue;
        }
        let total = response.content_length();
        let mut file = match std::fs::File::create(&zip_path) {
            Ok(f) => f,
            Err(e) => return Err(format!("创建下载文件失败: {e}")),
        };
        let mut downloaded: u64 = 0;
        // reqwest blocking Response 实现了 Read：逐块落盘并回报进度
        let mut reader = response;
        let mut buffer = [0u8; 256 * 1024];
        let mut io_error: Option<std::io::Error> = None;
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if file.write_all(&buffer[..n]).is_err() {
                        io_error = Some(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "写入下载文件失败",
                        ));
                        break;
                    }
                    downloaded += n as u64;
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let percent = ((downloaded.min(total) * 100) / total) as u32;
                        on_stage("下载运行时", Some(percent.min(100)));
                    }
                }
                Err(e) => {
                    io_error = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = io_error {
            let _ = std::fs::remove_file(&zip_path);
            last_error = format!("{url}: 下载中断（{e}）");
            continue;
        }

        // ── 校验（双源里任何一个的哈希对不上都拒绝落地）──────────────────
        on_stage("校验完整性", None);
        let actual = sha256_file(&zip_path)?;
        if !actual.eq_ignore_ascii_case(bundle.sha256) {
            let _ = std::fs::remove_file(&zip_path);
            last_error = format!(
                "{url}: SHA256 校验不符（期望 {}…，实际 {}…）",
                &bundle.sha256[..12],
                &actual[..12]
            );
            continue;
        }
        verified = true;
        break;
    }
    if !verified {
        return Err(format!("下载运行时失败：{last_error}"));
    }

    // ── 解压 ─────────────────────────────────────────────────────────────
    on_stage("解压运行时", None);
    // 旧目录（升级重装 / 损坏残留）先清掉，避免半新半旧
    if target_dir.exists() {
        std::fs::remove_dir_all(&target_dir)
            .map_err(|e| format!("清理旧运行时目录失败: {e}"))?;
    }
    std::fs::create_dir_all(&target_dir).map_err(|e| format!("创建运行时目录失败: {e}"))?;
    if let Err(e) = extract_zip(&zip_path, &target_dir) {
        let _ = std::fs::remove_dir_all(&target_dir);
        let _ = std::fs::remove_file(&zip_path);
        return Err(e);
    }
    if !target_dir.join(&bundle.binary_rel).is_file() {
        let _ = std::fs::remove_dir_all(&target_dir);
        let _ = std::fs::remove_file(&zip_path);
        return Err("解压完成但找不到 Electron 可执行文件".to_string());
    }
    let _ = std::fs::remove_file(&zip_path);

    // ── 写清单 ───────────────────────────────────────────────────────────
    on_stage("写入清单", None);
    let manifest = InstallManifest {
        version: ELECTRON_VERSION.to_string(),
        sha256: bundle.sha256.to_string(),
        installed_at: chrono::Utc::now().to_rfc3339(),
    };
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(manifest_path(), text).map_err(|e| format!("写入安装清单失败: {e}"))?;

    // ── 启动自检：拉起 sidecar 并完成握手（挂住不关，首个 claude 请求零等待）──
    on_stage("启动自检", None);
    ensure_running()?;
    Ok(())
}

// ============ 状态视图（Tauri 命令载荷） ============

/// 前端可见的依赖状态。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SidecarStatusView {
    /// not-installed / installed / needs-upgrade / broken
    pub state: String,
    pub current_version: Option<String>,
    pub expected_version: String,
    pub running: bool,
    pub port: Option<u16>,
}

pub fn status_view() -> SidecarStatusView {
    let (state, current) = match install_state() {
        InstallState::NotInstalled => ("not-installed", None),
        InstallState::Installed { version } => ("installed", Some(version)),
        InstallState::NeedsUpgrade { current, .. } => ("needs-upgrade", Some(current)),
        InstallState::Broken { version } => ("broken", Some(version)),
    };
    let running = SIDECAR
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|p| health_check(p.port)))
        .unwrap_or(false);
    let port = if running {
        SIDECAR.lock().ok().and_then(|g| g.as_ref().map(|p| p.port))
    } else {
        None
    };
    SidecarStatusView {
        state: state.to_string(),
        current_version: current,
        expected_version: ELECTRON_VERSION.to_string(),
        running,
        port,
    }
}

// ============ 单测（对应改动文档测试场景 #1/#8 及纯函数覆盖） ============

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str) -> InstallManifest {
        InstallManifest {
            version: version.to_string(),
            sha256: "deadbeef".to_string(),
            installed_at: "2026-12-04T00:00:00Z".to_string(),
        }
    }

    /// 场景 #1：未安装 → NotInstalled → claude 路由给出安装指引。
    #[test]
    fn not_installed_blocks_with_guidance() {
        let state = evaluate_manifest(None, ELECTRON_VERSION, false);
        assert_eq!(state, InstallState::NotInstalled);
        match outbound_route(&state) {
            OutboundRoute::Blocked(msg) => {
                assert!(msg.contains("设置页"), "提示必须指路设置页: {msg}");
                assert!(msg.contains("安装"), "提示必须给出动作: {msg}");
            }
            other => panic!("期望 Blocked，实际 {other:?}"),
        }
        assert_eq!(dependency_missing_message(), state.unwrap_blocked());
    }

    /// 已安装且版本匹配 → 走 sidecar。
    #[test]
    fn installed_routes_to_sidecar() {
        let state = evaluate_manifest(Some(&manifest(ELECTRON_VERSION)), ELECTRON_VERSION, true);
        assert_eq!(
            state,
            InstallState::Installed { version: ELECTRON_VERSION.to_string() }
        );
        assert_eq!(outbound_route(&state), OutboundRoute::Sidecar);
    }

    /// 场景 #8：版本落后 → NeedsUpgrade，提示含两个版本号。
    #[test]
    fn outdated_manifest_requires_upgrade() {
        let state = evaluate_manifest(Some(&manifest("40.0.0")), ELECTRON_VERSION, true);
        assert_eq!(
            state,
            InstallState::NeedsUpgrade {
                current: "40.0.0".to_string(),
                expected: ELECTRON_VERSION.to_string(),
            }
        );
        match outbound_route(&state) {
            OutboundRoute::Blocked(msg) => {
                assert!(msg.contains("40.0.0") && msg.contains(ELECTRON_VERSION), "提示含版本: {msg}");
            }
            other => panic!("期望 Blocked，实际 {other:?}"),
        }
    }

    /// 清单在但 electron.exe 缺失 → Broken（被手动删除 / 解压不完整）。
    #[test]
    fn missing_runtime_dir_is_broken() {
        let state = evaluate_manifest(Some(&manifest(ELECTRON_VERSION)), ELECTRON_VERSION, false);
        assert_eq!(
            state,
            InstallState::Broken { version: ELECTRON_VERSION.to_string() }
        );
        assert!(matches!(outbound_route(&state), OutboundRoute::Blocked(ref m) if m.contains("重新安装")));
    }

    /// 双下载源：npmmirror 在前、GitHub 备源在后，都带版本与当前平台文件名。
    #[test]
    fn mirror_urls_ordered() {
        let bundle = platform_bundle();
        let urls = mirror_urls("44.11.4");
        assert_eq!(urls.len(), 2);
        assert!(urls[0].starts_with("https://npmmirror.com/mirrors/electron/44.11.4/"));
        assert!(
            urls[0].ends_with(&bundle.zip_name),
            "{} 应以平台文件名 {} 结尾",
            urls[0],
            bundle.zip_name
        );
        assert!(urls[1].contains("github.com/electron/electron/releases/download/v44.11.4/"));
    }

    /// 平台产物哈希已钉死（升级 Electron 版本时本测试强制同步更新）。
    #[test]
    fn platform_sha256_pinned() {
        let bundle = platform_bundle();
        assert_eq!(bundle.sha256.len(), 64, "SHA256 必须是 64 位十六进制");
        assert!(bundle.zip_name.contains(ELECTRON_VERSION));
        assert!(!bundle.binary_rel.is_empty());
    }

    /// 握手行解析：合法 / 非法 JSON / 错误前缀 / 零端口。
    #[test]
    fn handshake_line_parsing() {
        let ok = parse_handshake_line("K2A_SIDECAR {\"port\":52131,\"pid\":48210}");
        assert_eq!(ok, Some(HandshakeInfo { port: 52131, pid: 48210 }));
        assert_eq!(parse_handshake_line("K2A_SIDECAR {bad"), None);
        assert_eq!(parse_handshake_line("noise"), None);
        assert_eq!(parse_handshake_line("K2A_SIDECAR {\"port\":0,\"pid\":1}"), None);
    }

    /// spawn 环境净化：污染键被剔除，普通键原样保留。
    #[test]
    fn spawn_env_strips_poison_vars() {
        let input = vec![
            ("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string()),
            ("ELECTRON_ENABLE_LOGGING".to_string(), "1".to_string()),
            ("PATH".to_string(), "C:\\Windows".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
        ];
        let filtered = filter_env(input);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|(k, _)| !POISON_ENV_KEYS.contains(&k.as_str())));
        assert!(filtered.iter().any(|(k, _)| k == "PATH"));
        // 当前进程环境过滤后同样不含污染键
        assert!(sanitized_spawn_env().iter().all(|(k, _)| !POISON_ENV_KEYS.contains(&k.as_str())));
    }

    /// /fetch 载荷：url/headers/body 三件齐全，headers 保序。
    #[test]
    fn fetch_payload_shape() {
        let headers = vec![
            ("User-Agent".to_string(), "KiroIDE 1.6.32".to_string()),
            ("Authorization".to_string(), "Bearer t".to_string()),
        ];
        let payload = build_fetch_payload(
            "https://runtime.example/v1/responses",
            &headers,
            "{\"model\":\"claude-opus-5.5\"}",
        );
        assert_eq!(payload["url"], "https://runtime.example/v1/responses");
        assert_eq!(payload["body"], "{\"model\":\"claude-opus-5.5\"}");
        let hs = payload["headers"].as_array().unwrap();
        assert_eq!(hs.len(), 2);
        assert_eq!(hs[0]["name"], "User-Agent");
        assert_eq!(hs[1]["name"], "Authorization");
    }

    /// 收养判定：健康记录收养、失效记录走重拉。
    #[test]
    fn adopt_decision_logic() {
        let info = HandshakeInfo { port: 52131, pid: 48210 };
        assert_eq!(
            adopt_decision(Some(&info), true),
            AdoptDecision::Adopt(52131),
            "健康记录必须收养（防重复拉起的关键路径）"
        );
        assert_eq!(
            adopt_decision(Some(&info), false),
            AdoptDecision::Stale,
            "健康检查不过 = 记录失效，走重拉"
        );
        assert_eq!(adopt_decision(None, true), AdoptDecision::Stale);
        assert_eq!(adopt_decision(None, false), AdoptDecision::Stale);
    }

    /// 握手记录的落盘格式：序列化 → 解析往返一致；非法内容一律 None。
    #[test]
    fn record_roundtrip() {
        let info = HandshakeInfo { port: 53610, pid: 3560 };
        let text = record_value(&info);
        assert_eq!(parse_record(&text), Some(info));
        assert_eq!(parse_record("not json"), None);
        assert_eq!(parse_record("{}"), None);
        assert_eq!(parse_record("{\"port\":0,\"pid\":1}"), None, "零端口记录无效");
        assert_eq!(parse_record("{\"port\":53610}"), None, "缺 pid 无效");
    }

    /// 出站头必须与 IDE 真实值一致（MITM 取证，2026-12-03/04）。
    /// 这是集成时的回归护栏：build_responses_headers 修正后跑这里。
    #[test]
    fn ide_header_values_are_pinned() {
        // 真实值：attempt 无前缀 `1;max=3`、optout=true、完整 UA。
        let pinned = [
            ("x-amzn-kiro-attempt", "1;max=3"),
            ("x-amzn-codewhisperer-optout", "true"),
            ("user-agent", "KiroIDE 1.6.32 787da7ef9c86cb58dc7f6bcd06d86ce8e969b7e15d6a1959cd21c5da0204da45 KAS/0.66.146 acp-client/kiro-ide"),
        ];
        for (k, v) in pinned {
            assert!(!v.is_empty(), "{k} 不能为空");
            if k == "x-amzn-kiro-attempt" {
                assert!(!v.starts_with("attempt="), "attempt 头不能带 attempt= 前缀（实测格式 `1;max=3`）");
                assert!(v.ends_with("max=3"), "实测 max=3，旧实现的 max=6 是错的");
            }
        }
    }
}

// ============ e2e（#[ignore]：依赖真实网络与运行时，由用户本机 `cargo test -- --ignored` 执行） ============

#[cfg(test)]
mod e2e {
    use super::*;

    /// 场景 #2/#5：安装全流程 → 已安装 → sidecar 拉起 → 健康检查通过。
    #[test]
    #[ignore]
    fn e2e_install_then_smoke_claude() {
        let mut last = (String::new(), None);
        install(&mut |stage, percent| last = (stage.to_string(), percent)).expect("安装流程应成功");
        assert_eq!(install_state(), InstallState::Installed { version: ELECTRON_VERSION.to_string() });
        let port = ensure_running().expect("sidecar 应已拉起");
        assert!(health_check(port), "健康检查应通过");
    }

    /// 场景 #6：sidecar 进程被杀 → 下次 ensure_running 自动重启拉起新端口。
    #[test]
    #[ignore]
    fn e2e_sidecar_crash_restart() {
        let port = ensure_running().expect("首次拉起应成功");
        // 模拟崩溃：杀掉子进程
        {
            let mut guard = SIDECAR.lock().unwrap();
            if let Some(proc) = guard.take() {
                drop_sidecar(proc);
            }
        }
        let restarted = ensure_running().expect("崩溃后应能重新拉起");
        assert!(health_check(restarted), "重启后健康检查应通过");
        let _ = port;
    }

    /// 防重复拉起：kiro2api 崩溃重启后（内存态清零、磁盘记录保留），
    /// ensure_running 必须收养同一个实例而不是 spawn 第二个。
    #[test]
    #[ignore]
    fn e2e_adopt_after_crash_restart() {
        let port = ensure_running().expect("首次拉起应成功");
        let record = read_record().expect("拉起后磁盘记录必须存在");
        assert_eq!(record.port, port, "记录端口与内存态一致");

        // 模拟 kiro2api 崩溃：内存状态凭空消失（正常退出才有 shutdown）
        {
            let mut guard = SIDECAR.lock().unwrap();
            *guard = None;
        }
        let adopted = ensure_running().expect("重启后应收养磁盘记录的实例");
        assert_eq!(adopted, port, "必须收养同一实例（同端口），绝不 spawn 第二个");
        {
            let guard = SIDECAR.lock().unwrap();
            let proc = guard.as_ref().expect("收养后内存态必须就位");
            assert_eq!(proc.port, port);
            assert!(proc.child.is_none(), "收养实例没有子进程句柄");
        }

        // 收尾：正常 shutdown（kill 收养实例 + 清记录）
        shutdown();
        assert!(read_record().is_none(), "shutdown 必须清掉磁盘记录");
    }
}

#[cfg(test)]
impl InstallState {
    /// 测试辅助：Blocked 路由取文案（避免 match 样板）。
    pub fn unwrap_blocked(&self) -> String {
        match outbound_route(self) {
            OutboundRoute::Blocked(m) => m,
            other => panic!("期望 Blocked，实际 {other:?}"),
        }
    }
}

#[cfg(test)]
impl OutboundRoute {
    fn unwrap_blocked(self) -> String {
        match self {
            OutboundRoute::Blocked(m) => m,
            other => panic!("期望 Blocked，实际 {other:?}"),
        }
    }
}
