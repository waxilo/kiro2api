//! 云池：跨机器共享同一批 Kiro 账号凭据的客户端（服务端见仓库 `server/`）。
//!
//! ## 一台设备可以绑多个池（每个池独立是主设备或从设备）
//!
//! `pool.json` 里的 `pools` 是一个数组，每个元素是一个池绑定：
//!
//! * **主设备**（绑定里有 `masterToken`）：本机上传账号创建该池（`POST /v1/pool`）→
//!   服务端返回池 `uuid` 与 `masterToken`。主设备凭 `x-pool-master` 管理该池的云端账号
//!   增删与从设备审批 / 移除；本机负责该池账号的续签并上传。
//! * **从设备**（绑定里没有 `masterToken`）：输入池 `uuid` 申请（`POST /v1/pool/:uuid/join`）
//!   → 等主设备同意（`pending`）→ 同意后凭 `x-pool-device: <device_id>` ping；被移除后
//!   ping 返回 `401 device_removed`，本机自动解除该池绑定并清掉该池的云端账号。
//!   已同意的从设备也可以把本机「登录的账号」上传到该池（`contribute_items`）：服务端允许
//!   新增条目或覆盖已标不可用的坏条目，上传后本机账号迁入该池云端目录，由主设备统一续签。
//! * 同一台设备可以同时是池 A 的主设备、池 B 的从设备，甚至创建 / 绑定多个池；
//!   各池账号都汇总到本机「账号」页（`cloud:<池 tag>:<key 哈希>`），但**角色按池判断**：
//!   主设备池的账号由本机续签并上传，从设备池的账号只从 ping 拉取、绝不本地续签。
//!   「云端管理」页只展示本机为主设备的池与账号。
//!
//! ## 续签（按池判断，只有主设备池做）
//!
//! * **未绑定云池**：本机的「登录的账号」由本机保活 / 代理循环自行续签（原有逻辑不变）。
//! * **主设备池**：池里的账号目录在 `accounts/cloud/<池 tag>/<key 哈希>/`，由**主设备
//!   本机续签**（保活 / 代理循环 / 手动刷新走同一套 `accounts::refresh`）；续签成功后
//!   立刻把新令牌 upsert 回该池的 `POST /v1/pool/:uuid/items`（见 `publish_cloud_refresh`）。
//!   同一身份在每个池里只有这一台机器在轮换 refreshToken，不会互相顶掉。
//! * **从设备池**：不续签（也不上传续签令牌），只定时 `ping` 服务端取该池最新 token 列表落盘
//!   （`kiro::auth::Auth::cloud_renewal_locked` 与 `accounts::refresh_candidate` 拦着）。
//!
//! 服务端不碰上游：`ping` 只读返回池里最新的条目（主设备续签上传后的结果）。ping 带回的
//! 令牌若比本机已有的更旧（主设备刚在本机续签、下一次 pong 还没回显），本地更新鲜的那份保留。
//!
//! ## 令牌不可用标记（401）
//!
//! 任一客户端（主设备或已同意的从设备）用池里的令牌打上游收到 **401** 时：
//! 本机把该云端账号标成不可用，并后台 `POST /v1/pool/:uuid/items/invalid` 上报
//! （`{ items: [{ key, access_token }] }`，服务端只存令牌哈希）。服务端只在该令牌仍是
//! 云端当前那条时才会标记；随后：
//!
//! * **主设备**看到不可用标记：本地已是更新的令牌（和云端标坏的那条不同）就直接上传覆盖，
//!   否则用 refreshToken 续签（续签成功照常上传新令牌）；
//! * **从设备**只有在本机令牌与云端标坏的那条不同时才可直接上传覆盖（服务端对从设备的
//!   `POST /items` 放行新增与这一种覆盖场景），否则等主设备续签；
//! * 任何客户端上传一条**不一样**的令牌都会覆盖并清掉不可用标记；重传同一条坏令牌不会。
//!
//! 配置在 `数据目录/pool.json`（旧版单池扁平结构会在启动时自动折算进 `pools[0]`）；
//! 后台每 2 分钟 ping 一轮（逐池），也可在云池页手动「立即 ping」。
//!
//! ## 远程域名访问
//!
//! 云池是**远端服务**：客户端默认服务地址是编译期常量 `https://kiro-pool.sloan.dpdns.org`
//! （与 workbuddy 助手的远端池同一套网关域名模式，容器接入共享网关 `gw_default`，不再默认
//! 本机回环 `http://127.0.0.1:8787`）。旧配置里遗留的内置默认回环地址会在加载时升级成远端
//! 域名，已绑定的池保留各自 `serverUrl`；本机直连调试仍可手动填回环地址。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::Emitter;

use crate::accounts::{self, AccountSource};
use crate::kiro::cli_bridge;
use crate::kiro::service;
use crate::paths;
use crate::prefs;

/// 远程云池地址（与 workbuddy 助手同一套远端池模式：客户端编译期常量指向网关域名，
/// 不是本机回环地址）。容器连上共享网关 `gw_default`，网关注册 `kiro-pool.sloan.dpdns.org`
/// → `kiro2api-pool:8787`；本机直连调试仍可改回 `http://127.0.0.1:8787`。
pub(crate) const DEFAULT_SERVER: &str = "https://kiro-pool.sloan.dpdns.org";
/// 旧版内置默认地址：只用于把历史配置里的默认值升级成远端域名（已绑定的池保留各自地址）。
const LEGACY_DEFAULT_SERVER: &str = "http://127.0.0.1:8787";
const TOKEN_FILE: &str = "kiro-auth-token.json";
const META_FILE: &str = "account.json";
/// 后台 ping 间隔与首轮延迟：首轮避开启动时那波模型 / 凭据刷新。
const SYNC_INTERVAL_SECS: u64 = 120;
const SYNC_FIRST_DELAY_SECS: u64 = 10;

// ── 配置 ──────────────────────────────────────────────────────────────────

/// 一个池绑定：本机与某个云池的关系（主设备 / 从设备、服务地址、绑定状态与缓存）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
struct PoolBinding {
    uuid: String,
    /// 该池的服务地址（不同池可以指向不同服务端）。
    server_url: String,
    /// 主设备令牌：Some = 本机是该池主设备，None = 从设备。
    master_token: Option<String>,
    /// 从设备申请已提交、等待主设备同意。
    pending: bool,
    /// 该池主设备的设备名（pong / join 响应里带回来，供从设备展示「主设备是谁」）。
    master_name: Option<String>,
    /// 本机在该池里的备注（主设备在云端管理里填的，pong 目录里带回）。
    remark: String,
    /// 池内设备目录（主设备 + 已同意从设备，含备注），pong 时刷新并缓存。
    peers: Vec<PoolPeer>,
    /// 上次 ping 成功时刻（Unix 毫秒）。
    last_sync_at: Option<i64>,
    /// 最近一次 ping 的一句话结论（展示在云池页）。
    note: Option<String>,
}

impl Default for PoolBinding {
    fn default() -> Self {
        Self {
            uuid: String::new(),
            server_url: DEFAULT_SERVER.to_string(),
            master_token: None,
            pending: false,
            master_name: None,
            remark: String::new(),
            peers: Vec::new(),
            last_sync_at: None,
            note: None,
        }
    }
}

impl PoolBinding {
    fn is_master(&self) -> bool {
        self.master_token.is_some()
    }

    fn role(&self) -> &'static str {
        if self.is_master() {
            "master"
        } else {
            "slave"
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PoolConfig {
    /// 默认云池服务地址（新建 / 绑定池时的默认值，每个池绑定各自保留 `serverUrl`）。
    server_url: String,
    /// 本机设备标识（首次启动生成，持久化）。
    device_id: String,
    /// 本机设备名（首次启动取主机名，持久化），在主设备的管理页里展示。
    device_name: String,
    /// 本机绑定的全部云池（可同时是多个池的主设备 / 从设备）。
    pools: Vec<PoolBinding>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER.to_string(),
            device_id: String::new(),
            device_name: String::new(),
            pools: Vec::new(),
        }
    }
}

impl PoolConfig {
    fn pool(&self, uuid: &str) -> Option<&PoolBinding> {
        self.pools.iter().find(|pool| pool.uuid == uuid)
    }

    fn pool_mut(&mut self, uuid: &str) -> Option<&mut PoolBinding> {
        self.pools.iter_mut().find(|pool| pool.uuid == uuid)
    }
}

/// 返回给前端的云池状态（多池）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PoolStatus {
    /// 新建 / 绑定池时的默认服务地址。
    pub(crate) server_url: String,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    /// 已绑定的全部云池（顺序 = 绑定的先后）。
    pub(crate) pools: Vec<PoolInfo>,
}

/// 一个已绑定云池的展示状态。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PoolInfo {
    pub(crate) uuid: String,
    pub(crate) server_url: String,
    /// `master` = 本机是该池主设备，`slave` = 从设备。
    pub(crate) role: String,
    /// 从设备：已提交绑定申请，等待主设备同意。
    pub(crate) pending: bool,
    /// 主设备名（从设备也能看到「主设备是谁」）。
    pub(crate) master_name: Option<String>,
    /// 本机在该池里的备注（主设备填的）。
    pub(crate) remark: String,
    /// 池内设备目录：主设备 + 已同意从设备（含名称与备注）。
    pub(crate) peers: Vec<PoolPeer>,
    pub(crate) last_sync_at: Option<i64>,
    pub(crate) note: Option<String>,
}

/// 池内一台设备（pong 的目录项，主设备与从设备都能看到）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct PoolPeer {
    pub(crate) device_id: String,
    pub(crate) name: String,
    pub(crate) remark: String,
    /// `master` / `device`
    pub(crate) role: String,
}

impl Default for PoolPeer {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            name: String::new(),
            remark: String::new(),
            role: "device".to_string(),
        }
    }
}

/// 主设备管理页里的一台从设备。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudDevice {
    pub(crate) device_id: String,
    pub(crate) name: String,
    /// 主设备给这台设备写的备注（空串 = 没写）。
    pub(crate) remark: String,
    /// `pending` / `approved` / `removed`
    pub(crate) status: String,
    pub(crate) created_at: Option<i64>,
    pub(crate) approved_at: Option<i64>,
    pub(crate) removed_at: Option<i64>,
    pub(crate) last_seen_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudMaster {
    pub(crate) device_id: Option<String>,
    pub(crate) name: String,
}

/// 主设备「云端管理」页的设备列表（针对某个池）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudDevices {
    pub(crate) master: CloudMaster,
    pub(crate) devices: Vec<CloudDevice>,
}

fn config_path() -> PathBuf {
    paths::get_data_path().join("pool.json")
}

static CONFIG_LOCK: Mutex<()> = Mutex::new(());
static SYNC_LOCK: Mutex<()> = Mutex::new(());

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 首次启动时取一个可读的设备名（主机名），失败用固定占位。
fn detect_device_name() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    if let Ok(output) = Command::new("hostname").output() {
        if output.status.success() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !name.is_empty() {
                return name;
            }
        }
    }
    "kiro2api-device".to_string()
}

/// 旧版 `pool.json` 是单池扁平结构（根上的 `uuid` / `masterToken` / ...）：
/// 读到就折算成 `pools[0]` 并删掉旧字段。返回是否动过 `value`。
fn migrate_legacy_config(value: &mut Value) -> bool {
    let Some(obj) = value.as_object_mut() else {
        return false;
    };
    if obj.contains_key("pools") {
        return false;
    }
    const LEGACY_KEYS: [&str; 8] = [
        "uuid",
        "masterToken",
        "pending",
        "masterName",
        "remark",
        "peers",
        "lastSyncAt",
        "note",
    ];
    let mut binding = serde_json::Map::new();
    for key in LEGACY_KEYS {
        if let Some(field) = obj.remove(key) {
            binding.insert(key.to_string(), field);
        }
    }
    let has_uuid = binding
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|uuid| !uuid.is_empty());
    if has_uuid {
        let server = obj
            .get("serverUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_SERVER)
            .to_string();
        binding.insert("serverUrl".to_string(), json!(server));
        obj.insert("pools".to_string(), Value::Array(vec![Value::Object(binding)]));
    } else {
        obj.insert("pools".to_string(), Value::Array(Vec::new()));
    }
    true
}

fn load_raw() -> PoolConfig {
    let path = config_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return PoolConfig::default();
    };
    let mut value = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("[pool] {} 解析失败，回退默认值: {error}", path.display());
            return PoolConfig::default();
        }
    };
    migrate_legacy_config(&mut value);
    match serde_json::from_value::<PoolConfig>(value) {
        Ok(cfg) => cfg,
        Err(error) => {
            eprintln!("[pool] {} 结构不对，回退默认值: {error}", path.display());
            PoolConfig::default()
        }
    }
}

/// 补齐 / 升级「默认服务地址」：空值用远端域名；仍是旧版内置回环默认值的也升到远端域名。
/// 已存在的池绑定各自的 `server_url` 不动（它们指向的池只在原服务端存在）。
fn normalize_default_server(cfg: &mut PoolConfig) -> bool {
    let cur = cfg.server_url.trim();
    if cur.is_empty() || cur == LEGACY_DEFAULT_SERVER {
        cfg.server_url = DEFAULT_SERVER.to_string();
        return true;
    }
    false
}

fn load_config() -> PoolConfig {
    let mut cfg = load_raw();
    let mut dirty = false;
    if cfg.device_id.trim().is_empty() {
        cfg.device_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        dirty = true;
    }
    if cfg.device_name.trim().is_empty() {
        cfg.device_name = detect_device_name();
        dirty = true;
    }
    if normalize_default_server(&mut cfg) {
        dirty = true;
    }
    for pool in &mut cfg.pools {
        if pool.server_url.trim().is_empty() {
            pool.server_url = cfg.server_url.clone();
            dirty = true;
        }
    }
    if dirty {
        let _ = save_config(&cfg);
    }
    cfg
}

fn save_config(cfg: &PoolConfig) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| format!("序列化云池配置失败：{e}"))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("写入云池配置失败：{e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("保存云池配置失败：{e}"))
}

fn update_config<R>(f: impl FnOnce(&mut PoolConfig) -> Result<R, String>) -> Result<R, String> {
    let _guard = CONFIG_LOCK
        .lock()
        .map_err(|_| "云池配置锁异常，请重启应用".to_string())?;
    let mut cfg = load_config();
    let result = f(&mut cfg)?;
    save_config(&cfg)?;
    Ok(result)
}

fn device_actor(cfg: &PoolConfig) -> String {
    format!("kiro2api:{}", cfg.device_id)
}

fn pool_info(pool: &PoolBinding) -> PoolInfo {
    PoolInfo {
        uuid: pool.uuid.clone(),
        server_url: pool.server_url.clone(),
        role: pool.role().to_string(),
        pending: pool.pending,
        master_name: pool.master_name.clone(),
        remark: pool.remark.clone(),
        peers: pool.peers.clone(),
        last_sync_at: pool.last_sync_at,
        note: pool.note.clone(),
    }
}

pub(crate) fn status() -> PoolStatus {
    let cfg = load_config();
    PoolStatus {
        server_url: cfg.server_url.clone(),
        device_id: cfg.device_id.clone(),
        device_name: cfg.device_name.clone(),
        pools: cfg.pools.iter().map(pool_info).collect(),
    }
}

// ── 本机云端账号目录（按池隔离） ──────────────────────────────────────────

fn cloud_root() -> PathBuf {
    paths::accounts_root().join("cloud")
}

fn key_hash(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex[..12].to_string()
}

/// 池目录名：由池 uuid 哈希得到的短 tag（不同池互不冲突）。
fn pool_tag(uuid: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(uuid.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex[..12].to_string()
}

fn pool_root(uuid: &str) -> PathBuf {
    cloud_root().join(pool_tag(uuid))
}

fn cloud_dir(uuid: &str, key: &str) -> PathBuf {
    pool_root(uuid).join(key_hash(key))
}

fn cloud_id(uuid: &str, key: &str) -> String {
    format!("cloud:{}:{}", pool_tag(uuid), key_hash(key))
}

fn meta_str<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).map(str::trim).unwrap_or("")
}

fn item_key(item: &Value) -> Option<String> {
    item.get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

fn json_str<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).map(str::trim).unwrap_or("")
}

fn json_i64(value: &Value, field: &str) -> Option<i64> {
    value.get(field).and_then(Value::as_i64)
}

fn read_json_file(path: &Path) -> Option<Value> {
    fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str(&raw).ok())
}

/// 云端账号目录所属的池 uuid（`account.json` 里的 `poolUuid`）。
pub(crate) fn dir_pool_uuid(dir: &Path) -> Option<String> {
    let raw = meta_str(&read_json_file(&dir.join(META_FILE))?, "poolUuid").to_string();
    if raw.is_empty() {
        None
    } else {
        Some(raw)
    }
}

/// 这个云端账号目录所属的池，本机是否是主设备。
///
/// 续签权限、能否在账号页删除、续签后上传到哪个池，都按这里判断 —— 一台设备可以
/// 同时是池 A 的主设备与池 B 的从设备，角色是按池而不是按整台机器定的。
pub(crate) fn dir_is_master(dir: &Path) -> bool {
    let Some(uuid) = dir_pool_uuid(dir) else {
        return false;
    };
    load_config().pools.iter().any(|pool| pool.uuid == uuid && pool.is_master())
}

/// 令牌的到期时刻（毫秒）：`expiresAt` 是 RFC3339 字符串。
fn token_expires_ms(token: &Value) -> Option<i64> {
    token
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.timestamp_millis())
}

/// `candidate` 是否比 `baseline` 更新鲜（到期更晚）。任一方没有到期时间都算「不更新」。
fn is_newer_token(candidate: &Value, baseline: &Value) -> bool {
    match (token_expires_ms(candidate), token_expires_ms(baseline)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// 把一个池条目落成本机凭据目录（令牌 + 可选的 IdC 注册文件 + 自述）。
fn write_cloud_item(uuid: &str, item: &Value) -> Result<PathBuf, String> {
    let key = item_key(item).ok_or_else(|| "云池条目缺少 key".to_string())?;
    let dir = cloud_dir(uuid, &key);
    fs::create_dir_all(&dir).map_err(|e| format!("创建云端账号目录失败：{e}"))?;

    let mut token = item
        .get("token")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    // 本机已有的令牌更新鲜（主设备刚续签并上传、下一次 pong 还没回显）：不回退成本地旧链，
    // 否则会把刚轮换掉、上游已经不认的 refreshToken 写回去。
    if let Some(local) = read_json_file(&dir.join(TOKEN_FILE)) {
        if is_newer_token(&local, &token) {
            return Ok(dir);
        }
    }
    if let Some(obj) = token.as_object_mut() {
        obj.remove("cachePath");
        let flat_at = json_str(item, "access_token");
        if !flat_at.is_empty() {
            obj.insert("accessToken".into(), json!(flat_at));
        }
        let flat_rt = json_str(item, "refresh_token");
        if !flat_rt.is_empty() {
            obj.insert("refreshToken".into(), json!(flat_rt));
        }
    }
    cli_bridge::write_secret_file(&dir.join(TOKEN_FILE), &token)?;

    if let Some(registration) = item.get("registration").filter(|value| value.is_object()) {
        let hash = token.get("clientIdHash").and_then(Value::as_str).unwrap_or("");
        if !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            cli_bridge::write_secret_file(&dir.join(format!("{hash}.json")), registration)?;
        }
    }

    let created_at_ms = read_json_file(&dir.join(META_FILE))
        .and_then(|meta| meta.get("createdAtMs").and_then(Value::as_i64))
        .filter(|value| *value > 0)
        .unwrap_or_else(now_ms);
    let invalid = item.get("invalid").and_then(Value::as_bool).unwrap_or(false);
    let meta = json!({
        "createdAtMs": created_at_ms,
        // 账号归属的池：续签权限、删除归属、云端管理页筛选都靠它
        "poolUuid": uuid,
        "poolKey": key,
        "email": item.get("email").cloned().unwrap_or(Value::Null),
        "label": item.get("label").cloned().unwrap_or(Value::Null),
        "invalid": invalid,
        "invalidAt": if invalid {
            item.get("invalid_at").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    });
    cli_bridge::write_secret_file(&dir.join(META_FILE), &meta)?;
    Ok(dir)
}

/// 把云端账号目录的 `account.json` 标成「令牌不可用 / 已恢复」（只改这两个字段，保留其余）。
fn set_meta_invalid(dir: &Path, invalid: bool, at: Option<i64>) {
    let path = dir.join(META_FILE);
    let Some(mut meta) = read_json_file(&path) else {
        return;
    };
    let Some(obj) = meta.as_object_mut() else {
        return;
    };
    obj.insert("invalid".to_string(), json!(invalid));
    obj.insert(
        "invalidAt".to_string(),
        match (invalid, at) {
            (true, Some(ts)) => json!(ts),
            _ => Value::Null,
        },
    );
    let _ = cli_bridge::write_secret_file(&path, &meta);
}

/// 条目里的 access_token：扁平字段优先，退回 `token.accessToken`（和服务端的口径一致）。
fn item_access_token(item: &Value) -> String {
    let flat = json_str(item, "access_token");
    if !flat.is_empty() {
        return flat.to_string();
    }
    item.get("token")
        .and_then(|token| token.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// 移除某池目录里不在 `keep_keys` 中的云端账号（池里已删 / 旧残留）。
fn prune_cloud(uuid: &str, keep_keys: &HashSet<String>) -> usize {
    let root = pool_root(uuid);
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let key = read_json_file(&dir.join(META_FILE))
            .and_then(|meta| meta.get("poolKey").and_then(Value::as_str).map(str::to_string));
        let keep = key.as_deref().is_some_and(|key| keep_keys.contains(key));
        if !keep && fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 清掉某个池的全部本机云端账号目录。
fn remove_pool_accounts(uuid: &str) -> usize {
    let root = pool_root(uuid);
    if !root.exists() {
        return 0;
    }
    let count = fs::read_dir(&root)
        .map(|entries| entries.flatten().filter(|entry| entry.path().is_dir()).count())
        .unwrap_or(0);
    if fs::remove_dir_all(&root).is_ok() {
        count
    } else {
        0
    }
}

/// 让出某个池的账号目录：主设备把账号迁回「登录的账号」（本来就是主设备自己登录的），
/// 从设备直接删掉（凭据来自主设备，不属于本机登录）。
/// 返回 `(受影响的账号数, 旧云端 id → 新登录 id)`。
fn release_pool_accounts(uuid: &str, restore_login: bool) -> (usize, Vec<(String, String)>) {
    if !restore_login {
        return (remove_pool_accounts(uuid), Vec::new());
    }
    let root = pool_root(uuid);
    if !root.exists() {
        return (0, Vec::new());
    }
    let mut affected = 0;
    let mut remapped = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Some(name) = dir.file_name().and_then(|name| name.to_str()).map(str::to_string) else {
                continue;
            };
            let old_id = format!("cloud:{}:{}", pool_tag(uuid), name);
            match accounts::restore_login_from_cloud_dir(&dir) {
                Some(new_id) => {
                    affected += 1;
                    remapped.push((old_id, new_id));
                }
                None => {
                    crate::diag::log(&format!(
                        "[pool] 恢复登录账号失败（池 {}）：{name} 缺少令牌",
                        pool_tag(uuid)
                    ));
                    if fs::remove_dir_all(&dir).is_ok() {
                        affected += 1;
                    }
                }
            }
        }
    }
    let _ = fs::remove_dir_all(&root);
    (affected, remapped)
}

/// 账号目录让出后的收尾：迁移身份 / 额度缓存，当前选中项指向恢复后的登录账号。
fn finalize_release(affected: usize, remapped: &[(String, String)]) {
    for (old_id, new_id) in remapped {
        if let Err(error) = prefs::migrate_account_cache(old_id, new_id) {
            crate::diag::log(&format!("[pool] 迁移账号缓存失败：{error}"));
        }
    }
    if let Some(active) = prefs::active_account_pref() {
        if let Some((_, new_id)) = remapped.iter().find(|(old_id, _)| old_id == &active) {
            if let Err(error) = prefs::store_active_account(Some(new_id)) {
                crate::diag::log(&format!("[pool] 恢复后切换当前账号失败：{error}"));
            }
        }
    }
    if affected > 0 {
        prefs::clear_account_caches().ok();
    }
}

/// 把某池 pong 回来的整池令牌落盘：写有变化的目录，剪掉该池里已经没有的。
fn apply_snapshot(uuid: &str, items: &[Value]) -> Result<usize, String> {
    let mut keep = HashSet::new();
    let mut written = 0;
    for item in items {
        let Some(key) = item_key(item) else {
            continue;
        };
        match write_cloud_item(uuid, item) {
            Ok(_) => {
                keep.insert(key);
                written += 1;
            }
            Err(error) => crate::diag::log(&format!("[pool] 写入云端账号失败（{key}）：{error}")),
        }
    }
    let pruned = prune_cloud(uuid, &keep);
    if pruned > 0 {
        crate::diag::log(&format!(
            "[pool] 已清理 {pruned} 个本地云端账号（池 {}）",
            pool_tag(uuid)
        ));
    }
    Ok(written)
}

/// 旧版单池布局 `accounts/cloud/<key 哈希>/` → 多池布局 `accounts/cloud/<池 tag>/<key 哈希>/`，
/// 并给 `account.json` 补上 `poolUuid`。只在启动时调用一次。
fn migrate_legacy_cloud_dirs(cfg: &PoolConfig) {
    let root = cloud_root();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let tags: HashSet<String> = cfg.pools.iter().map(|pool| pool_tag(&pool.uuid)).collect();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if tags.contains(&name) {
            continue; // 已是新布局（池目录）
        }
        // 旧布局目录：从 meta 读 poolUuid；没有就归给唯一的绑定池
        let meta = read_json_file(&dir.join(META_FILE));
        let uuid = meta
            .as_ref()
            .map(|meta| meta_str(meta, "poolUuid").to_string())
            .filter(|uuid| cfg.pools.iter().any(|pool| &pool.uuid == uuid))
            .or_else(|| {
                if cfg.pools.len() == 1 {
                    Some(cfg.pools[0].uuid.clone())
                } else {
                    None
                }
            });
        let Some(uuid) = uuid else {
            continue;
        };
        let dest_root = root.join(pool_tag(&uuid));
        let dest = dest_root.join(&name);
        if dest.exists() || fs::create_dir_all(&dest_root).is_err() {
            continue;
        }
        if fs::rename(&dir, &dest).is_err() {
            continue;
        }
        if let Some(mut meta) = meta {
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("poolUuid".to_string(), json!(uuid));
                let _ = cli_bridge::write_secret_file(&dest.join(META_FILE), &meta);
            }
        }
    }
}

/// 启动时调用一次：把旧版单池配置折算成多池结构落盘，并迁移旧云端账号目录布局。
pub(crate) fn init() {
    let needs_save = fs::read_to_string(config_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|mut value| migrate_legacy_config(&mut value));
    if needs_save {
        let _ = update_config(|_| Ok(()));
    }
    let cfg = load_config();
    migrate_legacy_cloud_dirs(&cfg);
}

// ── 主设备：续签后上传 ────────────────────────────────────────────────────

/// 从本机云端账号目录拼出一条池条目（token + 可选 IdC registration + 身份字段）。
fn item_from_cloud_dir(dir: &Path) -> Option<Value> {
    let meta = read_json_file(&dir.join(META_FILE));
    let key = meta
        .as_ref()
        .and_then(|meta| meta.get("poolKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())?
        .to_string();
    let mut token = read_json_file(&dir.join(TOKEN_FILE))?;
    if let Some(obj) = token.as_object_mut() {
        obj.remove("cachePath");
    }
    let hash = token
        .get("clientIdHash")
        .and_then(Value::as_str)
        .filter(|hash| !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit()));
    let registration = hash.and_then(|hash| read_json_file(&dir.join(format!("{hash}.json"))));
    let pick = |field: &str| -> Option<String> {
        meta.as_ref()
            .and_then(|meta| meta.get(field))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let email = pick("email").or_else(|| {
        token
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    });
    let label = pick("label").or_else(|| email.clone()).unwrap_or_else(|| key.clone());
    let mut item = json!({
        "key": key,
        "label": label,
        "email": email,
        "token": token,
    });
    if let Some(registration) = registration {
        item["registration"] = registration;
    }
    Some(item)
}

/// 把本机某池的云端账号目录拼成条目 upsert 回该池（`POST /items`）。
///
/// `headers` 决定身份：主设备带 `x-pool-master`（任意 upsert），从设备带 `x-pool-device`
/// （服务端只为「覆盖已标不可用且令牌不同」的条目放行）。上传成功后本地清掉不可用标记。
fn upload_cloud_item(
    dir: &Path,
    cfg: &PoolConfig,
    base: &str,
    uuid: &str,
    headers: &[(&str, &str)],
    action: &str,
) -> Result<(), String> {
    let Some(item) = item_from_cloud_dir(dir) else {
        return Ok(());
    };
    let key = item_key(&item).unwrap_or_default();
    let actor = device_actor(cfg);
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/items"),
        &actor,
        headers,
        Some(&json!({ "items": [item], "actor": actor })),
    )?;
    if resp.status != 200 {
        return Err(api_error(action, &resp));
    }
    set_meta_invalid(dir, false, None);
    crate::diag::log(&format!("[pool] 已上传令牌：{key}（池 {}）", pool_tag(uuid)));
    Ok(())
}

/// 主设备把本机续签后的单个云端账号 upsert 回所属池（`POST /items`），从设备下一轮 ping 即拿到。
fn push_cloud_item(dir: &Path, uuid: &str) -> Result<(), String> {
    let cfg = load_config();
    let Some(binding) = cfg.pool(uuid) else {
        return Ok(());
    };
    let Some(token) = binding.master_token.clone() else {
        return Ok(()); // 从设备池：不上传（除覆盖坏令牌外）
    };
    let base = normalize_base(&binding.server_url)?;
    let key = read_json_file(&dir.join(META_FILE))
        .and_then(|meta| meta.get("poolKey").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    upload_cloud_item(
        dir,
        &cfg,
        &base,
        uuid,
        &[("x-pool-master", token.as_str())],
        "上传续签令牌",
    )?;
    let _ = update_config(|cfg| {
        if let Some(pool) = cfg.pool_mut(uuid) {
            pool.note = Some(format!("已续签并上传 {key}"));
        }
        Ok(())
    });
    Ok(())
}

/// 从设备本地有一份和云端不可用令牌**不同**的令牌时，以从设备身份把它传上去覆盖掉那条坏令牌。
fn overwrite_invalid_item(dir: &Path, uuid: &str) -> Result<(), String> {
    let cfg = load_config();
    let Some(binding) = cfg.pool(uuid) else {
        return Ok(());
    };
    if binding.is_master() || binding.pending || !valid_device_id(&cfg.device_id) {
        return Ok(());
    }
    let base = normalize_base(&binding.server_url)?;
    upload_cloud_item(
        dir,
        &cfg,
        &base,
        uuid,
        &[("x-pool-device", cfg.device_id.as_str())],
        "覆盖不可用令牌",
    )
}

/// 主设备本机续签完某个云端账号之后的回调：后台线程把新令牌上传回它所属的池。
///
/// 放后台线程是因为续签发生在代理请求 / 保活路径上，云池服务慢或不可达都不能拖住它们；
/// 失败只记日志，本地令牌已是最新，下一轮续签或下一次手动刷新还会再试。
pub(crate) fn publish_cloud_refresh(dir: PathBuf) {
    let Some(uuid) = dir_pool_uuid(&dir) else {
        return;
    };
    if !load_config().pools.iter().any(|pool| pool.uuid == uuid && pool.is_master()) {
        return;
    }
    thread::spawn(move || {
        if let Err(error) = push_cloud_item(&dir, &uuid) {
            crate::diag::log(&format!("[pool] 上传续签后的令牌失败：{error}"));
        }
    });
}

// ── 令牌不可用上报（任一客户端用云端令牌触发 401） ────────────────────────

/// 把「key + accessToken 用出 401」上报到该账号所属池；`dir` 是云端账号目录（读 poolUuid / poolKey）。
fn report_invalid_inner(dir: &Path, access_token: &str, uuid: &str) -> Result<(), String> {
    let cfg = load_config();
    let Some(binding) = cfg.pool(uuid) else {
        return Ok(());
    };
    if binding.pending && !binding.is_master() {
        return Ok(());
    }
    let base = normalize_base(&binding.server_url)?;
    let key = read_json_file(&dir.join(META_FILE))
        .and_then(|meta| meta.get("poolKey").and_then(Value::as_str).map(str::to_string))
        .filter(|key| !key.trim().is_empty());
    let Some(key) = key else {
        return Ok(());
    };
    let actor = device_actor(&cfg);
    let extra: Vec<(&str, &str)> = match binding.master_token.as_deref() {
        Some(token) => vec![("x-pool-master", token)],
        None => vec![("x-pool-device", cfg.device_id.as_str())],
    };
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/items/invalid"),
        &actor,
        &extra,
        Some(&json!({
            "items": [{ "key": key, "access_token": access_token }],
            "actor": actor,
        })),
    )?;
    if resp.status != 200 {
        return Err(api_error("上报不可用令牌", &resp));
    }
    crate::diag::log(&format!("[pool] 已上报不可用令牌（401）：{key}"));
    Ok(())
}

/// 任一客户端使用云端令牌打上游收到 401 时调用：
///
/// 1. 立刻把本机这份云端账号标成不可用（账号页显示「不可用」+ 说明，不必等下一轮 ping）；
/// 2. 后台线程上报该账号所属池的 `POST /v1/pool/:uuid/items/invalid`，把云端这条令牌标成不可用。
///
/// 同一目录 + 同一令牌 60 秒内只报一次。上报结果是 `stale`（云端已是另一条更新令牌）
/// 也不影响本机标记：本机手里这条令牌确实 401 了，等下一轮 ping / 续签覆盖。
pub(crate) fn report_invalid_token(dir: PathBuf, access_token: String) {
    let token = access_token.trim().to_string();
    if token.is_empty() {
        return;
    }
    set_meta_invalid(&dir, true, Some(now_ms()));
    {
        static REPORTED: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
        let map = REPORTED.get_or_init(|| Mutex::new(HashMap::new()));
        let Ok(mut guard) = map.lock() else {
            return;
        };
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        let throttle_key = format!("{}|{:x}", dir.display(), hasher.finalize());
        let now = now_ms();
        if guard
            .get(&throttle_key)
            .is_some_and(|last| now - *last < 60_000)
        {
            return;
        }
        guard.insert(throttle_key, now);
    }
    if let Some(app) = crate::APP_HANDLE.get() {
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    let Some(uuid) = dir_pool_uuid(&dir) else {
        return;
    };
    thread::spawn(move || {
        if let Err(error) = report_invalid_inner(&dir, &token, &uuid) {
            crate::diag::log(&format!("[pool] 上报不可用令牌失败：{error}"));
        }
    });
}

/// ping 回来的某池条目里有 `invalid: true`：尝试自愈（后台线程，串行）。
///
/// * 本机令牌与云端标坏的那条不一样 → 直接传上去覆盖（主设备 / 从设备各用自己的头）；
/// * 一样（或本地没有）且本机是该池主设备 → 用 refreshToken 续签，成功后自动上传新令牌；
/// * 从设备没有不同令牌可覆盖时只能等主设备续签。
fn heal_invalid_items(uuid: &str, items: &[Value]) {
    let invalid: Vec<(String, String)> = items
        .iter()
        .filter(|item| item.get("invalid").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|item| Some((item_key(item)?, item_access_token(item))))
        .collect();
    if invalid.is_empty() {
        return;
    }
    let uuid = uuid.to_string();
    thread::spawn(move || {
        static HEAL_LOCK: Mutex<()> = Mutex::new(());
        let Ok(_guard) = HEAL_LOCK.try_lock() else {
            return; // 已有一轮自愈在跑
        };
        let cfg = load_config();
        let Some(binding) = cfg.pool(&uuid) else {
            return;
        };
        let master = binding.is_master();
        for (key, server_token) in invalid {
            let dir = cloud_dir(&uuid, &key);
            let local_token = read_json_file(&dir.join(TOKEN_FILE))
                .map(|token| json_str(&token, "accessToken").to_string())
                .unwrap_or_default();
            if !local_token.is_empty() && local_token != server_token {
                let result = if master {
                    push_cloud_item(&dir, &uuid)
                } else {
                    overwrite_invalid_item(&dir, &uuid)
                };
                match result {
                    Ok(()) => crate::diag::log(&format!(
                        "[pool] 已用本机不同令牌覆盖不可用条目：{key}"
                    )),
                    Err(error) => crate::diag::log(&format!(
                        "[pool] 覆盖不可用条目失败（{key}）：{error}"
                    )),
                }
                continue;
            }
            if master {
                match accounts::refresh(&cloud_id(&uuid, &key), accounts::RefreshMode::Manual) {
                    Ok(outcome) if outcome.is_refreshed() => {
                        crate::diag::log(&format!("[pool] 已续签不可用条目：{key}"));
                    }
                    Ok(_) => crate::diag::log(&format!(
                        "[pool] 不可用条目未续签（本轮跳过）：{key}"
                    )),
                    Err(error) => crate::diag::log(&format!(
                        "[pool] 续签不可用条目失败（{key}）：{error}"
                    )),
                }
            }
        }
    });
}

// ── HTTP ──────────────────────────────────────────────────────────────────

fn http() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // 服务端的 ping 会串行处理，客户端给足余量。
        Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

struct ApiResp {
    status: u16,
    body: Value,
}

fn request(
    method: &str,
    url: &str,
    actor: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<ApiResp, String> {
    let client = http();
    let mut req = match method {
        "GET" => client.get(url),
        "POST" => client.post(url),
        "DELETE" => client.delete(url),
        other => return Err(format!("不支持的 HTTP 方法：{other}")),
    };
    req = req.header("x-pool-actor", actor);
    for (name, value) in extra_headers {
        req = req.header(*name, *value);
    }
    if let Some(payload) = body {
        req = req.json(payload);
    }
    let response = req.send().map_err(|e| {
        format!(
            "连接云池服务失败：{}",
            crate::kiro::net::describe_reqwest_error(&e)
        )
    })?;
    let status = response.status().as_u16();
    let text = response.text().unwrap_or_default();
    let body: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    Ok(ApiResp { status, body })
}

fn api_error(action: &str, resp: &ApiResp) -> String {
    let detail = resp
        .body
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| resp.body.get("message").and_then(Value::as_str))
        .unwrap_or("未知错误");
    format!("{action}失败（HTTP {}）：{detail}", resp.status)
}

fn normalize_base(raw: &str) -> Result<String, String> {
    let base = raw.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err("请填写云池服务地址".to_string());
    }
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("云池服务地址需以 http:// 或 https:// 开头".to_string());
    }
    Ok(base)
}

fn is_uuid(raw: &str) -> bool {
    let parts: Vec<&str> = raw.split('-').collect();
    parts.len() == 5
        && parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
        && raw.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// 某池主设备管理接口的前置校验：该池已绑定且本机持有它的 masterToken。
/// 返回 `(base_url, master_token)`。
fn require_master(cfg: &PoolConfig, uuid: &str) -> Result<(String, String), String> {
    let Some(binding) = cfg.pool(uuid) else {
        return Err("尚未绑定该云池".to_string());
    };
    let Some(token) = binding.master_token.clone() else {
        return Err("只有主设备可以管理该云池".to_string());
    };
    let base = normalize_base(&binding.server_url)?;
    Ok((base, token))
}

// ── 上传准备 / 本地搬移 ───────────────────────────────────────────────────

struct PreparedUpload {
    items: Vec<Value>,
    /// (旧账号 id, 旧目录, 池 key)
    moves: Vec<(String, PathBuf, String)>,
}

fn item_from_local(
    info: &accounts::AccountInfo,
    identities: &HashMap<String, prefs::AccountIdentity>,
) -> Result<Value, String> {
    let dir = PathBuf::from(&info.path);
    let token = read_json_file(&dir.join(TOKEN_FILE))
        .ok_or_else(|| format!("账号 {} 的凭据文件不存在，请重新扫描后再试", info.label))?;
    let hash = token
        .get("clientIdHash")
        .and_then(Value::as_str)
        .filter(|value| value.chars().all(|c| c.is_ascii_hexdigit()) && !value.is_empty());
    let registration = hash.and_then(|hash| read_json_file(&dir.join(format!("{hash}.json"))));

    let email = identities
        .get(&info.id)
        .and_then(|identity| identity.email.clone())
        .or_else(|| info.email.clone())
        .or_else(|| token.get("email").and_then(Value::as_str).map(str::to_string))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let profile_arn = token
        .get("profileArn")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    // 跨机身份锚点：邮箱优先，其次 profileArn，再退 clientIdHash / 本地 id 哈希。
    // 前两者在不同机器上稳定一致；后两者只保证本机唯一，跨机会被当成不同账号。
    let key = email
        .as_ref()
        .map(|value| value.to_lowercase())
        .or_else(|| profile_arn.clone())
        .or_else(|| hash.map(|hash| format!("idc:{hash}")))
        .unwrap_or_else(|| format!("login:{}", key_hash(&info.id)));

    let mut token = token;
    if let Some(obj) = token.as_object_mut() {
        obj.remove("cachePath");
    }
    let mut item = json!({
        "key": key,
        "label": email.clone().unwrap_or_else(|| info.label.clone()),
        "email": email,
        "token": token,
    });
    if let Some(registration) = registration {
        item["registration"] = registration;
    }
    Ok(item)
}

/// 只有本应用「登录的账号」可以上传：桌面端 / kiro-cli 凭据归各自程序管理，
/// 云池账号已经是云端副本，都不允许再上传。
fn ensure_uploadable_source(source: AccountSource) -> Result<(), String> {
    if source != AccountSource::Login {
        return Err(
            "只有「登录的账号」可以上传到云池（桌面端与 kiro-cli 账号由各自程序管理凭据）"
                .to_string(),
        );
    }
    Ok(())
}

/// 只允许上传「登录的账号」：桌面端 / kiro-cli 的凭据归各自程序管理。
fn prepare_upload(account_ids: &[String]) -> Result<PreparedUpload, String> {
    if account_ids.is_empty() {
        return Err("请至少选择一个要上传的账号".to_string());
    }
    let view = accounts::list();
    let identities = prefs::account_identities();
    let mut items = Vec::new();
    let mut moves: Vec<(String, PathBuf, String)> = Vec::new();
    let mut seen = HashSet::new();
    for id in account_ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let info = view
            .accounts
            .iter()
            .find(|account| &account.id == id)
            .ok_or_else(|| format!("账号不存在或已失效：{id}"))?;
        ensure_uploadable_source(info.source)?;
        let item = item_from_local(info, &identities)?;
        let key = item_key(&item).ok_or_else(|| "无法推导账号标识".to_string())?;
        moves.push((id.clone(), PathBuf::from(&info.path), key));
        items.push(item);
    }
    Ok(PreparedUpload { items, moves })
}

/// 服务端已接收：把本机凭据搬进该池的 `accounts/cloud/<池 tag>/` 并从原目录移除，
/// 避免同一个账号同时存在「本地登录」与「云端」两份（本地保活与云端各续一次会把单链顶死）。
fn apply_local_moves(items: &[Value], moves: &[(String, PathBuf, String)], uuid: &str) {
    let active_before = prefs::active_account_pref();
    let mut moved_active: Option<String> = None;
    for (old_id, old_dir, key) in moves {
        let item = items
            .iter()
            .find(|item| item_key(item).as_deref() == Some(key.as_str()))
            .cloned()
            .unwrap_or(Value::Null);
        if let Err(error) = write_cloud_item(uuid, &item) {
            crate::diag::log(&format!("[pool] 写入云端账号失败（{key}）：{error}"));
            continue;
        }
        if old_dir == &paths::own_credential_dir() {
            let token = read_json_file(&old_dir.join(TOKEN_FILE));
            if let Some(hash) = token
                .as_ref()
                .and_then(|token| token.get("clientIdHash"))
                .and_then(Value::as_str)
                .filter(|hash| hash.chars().all(|c| c.is_ascii_hexdigit()))
            {
                let _ = fs::remove_file(old_dir.join(format!("{hash}.json")));
            }
            let _ = fs::remove_file(old_dir.join(TOKEN_FILE));
        } else if old_dir.exists() {
            let _ = fs::remove_dir_all(old_dir);
        }
        if active_before.as_deref() == Some(old_id.as_str()) {
            moved_active = Some(cloud_id(uuid, key));
        }
    }
    if let Some(new_id) = moved_active {
        if let Err(error) = accounts::select(&new_id) {
            crate::diag::log(&format!("[pool] 上传后切换当前账号失败：{error}"));
        }
    }
}

// ── 上传 / 绑定 / 解绑 ────────────────────────────────────────────────────

/// 创建新云池：把选中的「登录的账号」提交到云池，服务端颁发 uuid 与 masterToken，
/// 本机成为该池主设备；之后该池的账号由本机续签并上传（从设备只从云端取）。
///
/// 一个设备可绑定多个池：这里允许在已有绑定的情况下继续创建新池，每个池独立。
pub(crate) fn upload(account_ids: Vec<String>, server_url: Option<String>) -> Result<PoolStatus, String> {
    let cfg = load_config();
    let base = match server_url {
        Some(raw) => normalize_base(&raw)?,
        None => normalize_base(&cfg.server_url)?,
    };
    let prep = prepare_upload(&account_ids)?;
    let actor = device_actor(&cfg);
    let body = json!({
        "items": prep.items,
        "deviceId": cfg.device_id,
        "deviceName": cfg.device_name,
        "actor": actor,
    });
    let resp = request("POST", &format!("{base}/v1/pool"), &actor, &[], Some(&body))?;
    if resp.status != 201 {
        return Err(api_error("创建云池", &resp));
    }
    let uuid = resp
        .body
        .get("uuid")
        .and_then(Value::as_str)
        .ok_or_else(|| "云池服务没有返回池 uuid".to_string())?
        .to_string();
    let master_token = resp
        .body
        .get("masterToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "云池服务没有返回主设备令牌".to_string())?
        .to_string();

    let count = prep.items.len();
    update_config(|cfg| {
        if cfg.pools.iter().any(|pool| pool.uuid == uuid) {
            return Err("该云池已在本机绑定".to_string());
        }
        cfg.pools.push(PoolBinding {
            uuid: uuid.clone(),
            server_url: base.clone(),
            master_token: Some(master_token),
            pending: false,
            master_name: None,
            remark: String::new(),
            peers: Vec::new(),
            last_sync_at: Some(now_ms()),
            note: Some(format!("已上传 {count} 个账号，本机为云池主设备")),
        });
        Ok(())
    })?;

    apply_local_moves(&prep.items, &prep.moves, &uuid);
    // 立刻 ping 一次：把本机落盘最新一份（顺带更新 peers / lastSyncAt）。
    if let Err(error) = ping_one(&uuid) {
        crate::diag::log(&format!("[pool] 上传后的首轮 ping 失败：{error}"));
    }
    Ok(status())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinState {
    Approved,
    Pending,
    Removed,
}

fn request_join(base: &str, uuid: &str, cfg: &PoolConfig) -> Result<ApiResp, String> {
    let actor = device_actor(cfg);
    let body = json!({
        "deviceId": cfg.device_id,
        "deviceName": cfg.device_name,
        "actor": actor,
    });
    request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/join"),
        &actor,
        &[],
        Some(&body),
    )
}

/// join / ping 响应里的 `master.name`（主设备身份）。
fn join_master_name(body: &Value) -> Option<String> {
    body.get("master")
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// 解析 pong 里的设备目录：`master.name` + `devices`（主设备 + 已同意从设备，含备注）。
fn parse_directory(body: &Value) -> (Option<String>, Vec<PoolPeer>) {
    let master = join_master_name(body);
    let peers = body
        .get("devices")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let device_id = json_str(row, "deviceId").to_string();
                    if device_id.is_empty() {
                        return None;
                    }
                    let name = json_str(row, "name");
                    let role = json_str(row, "role");
                    Some(PoolPeer {
                        device_id,
                        name: if name.is_empty() {
                            "未命名设备".to_string()
                        } else {
                            name.to_string()
                        },
                        remark: json_str(row, "remark").to_string(),
                        role: if role == "master" { "master" } else { "device" }.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (master, peers)
}

fn join_state(resp: &ApiResp) -> Result<JoinState, String> {
    match resp.status {
        200 => Ok(JoinState::Approved),
        202 => Ok(JoinState::Pending),
        401 if json_str(&resp.body, "error") == "device_removed" => Ok(JoinState::Removed),
        404 => Err("云池不存在或已在其它设备上删除".to_string()),
        _ => Err(api_error("申请绑定云池", resp)),
    }
}

/// 绑定一个已有云池（本机成为该池从设备）：输入主设备分享的池 uuid 发起申请；
/// 主设备同意前处于 `pending`，同意后本机 cron ping 会自动拉回该池账号。
/// 一个设备可以绑定多个池（各自独立）；同一个 uuid 不能重复绑定。
pub(crate) fn bind(raw_uuid: String, server_url: Option<String>) -> Result<PoolStatus, String> {
    let uuid = raw_uuid.trim().to_string();
    if !is_uuid(&uuid) {
        return Err("池 UUID 格式不对（应为 8-4-4-4-12 的十六进制）".to_string());
    }
    let cfg = load_config();
    if cfg.pools.iter().any(|pool| pool.uuid == uuid) {
        return Err("该云池已在本机绑定，无需重复绑定".to_string());
    }
    let base = match server_url {
        Some(raw) => normalize_base(&raw)?,
        None => normalize_base(&cfg.server_url)?,
    };
    let resp = request_join(&base, &uuid, &cfg)?;
    match join_state(&resp)? {
        JoinState::Removed => {
            Err("本设备已被主设备移除，无法绑定这个云池；请让主设备在云端管理里重新同意".to_string())
        }
        JoinState::Pending => {
            let master_name = join_master_name(&resp.body);
            update_config(|cfg| {
                cfg.pools.push(PoolBinding {
                    uuid: uuid.clone(),
                    server_url: base.clone(),
                    master_token: None,
                    pending: true,
                    master_name,
                    remark: String::new(),
                    peers: Vec::new(),
                    last_sync_at: None,
                    note: Some("已提交绑定申请，等待主设备同意".to_string()),
                });
                Ok(())
            })?;
            Ok(status())
        }
        JoinState::Approved => {
            let master_name = join_master_name(&resp.body);
            update_config(|cfg| {
                cfg.pools.push(PoolBinding {
                    uuid: uuid.clone(),
                    server_url: base.clone(),
                    master_token: None,
                    pending: false,
                    master_name,
                    remark: String::new(),
                    peers: Vec::new(),
                    last_sync_at: None,
                    note: Some("主设备已同意，正在同步云端账号".to_string()),
                });
                Ok(())
            })?;
            if let Err(error) = ping_one(&uuid) {
                crate::diag::log(&format!("[pool] 绑定后的首轮 ping 失败：{error}"));
            }
            Ok(status())
        }
    }
}

/// 解绑某一个池：主设备 `delete_pool = true` 时连服务端池一起删（所有绑定该池的设备失效）；
/// 从设备只能在本机解绑（服务端记录留给主设备在管理页移除）。
/// 两种情况都只清掉**这个池**的本机云端账号目录，不影响本机绑定的其它池。
pub(crate) fn unbind(uuid: String, delete_pool: bool) -> Result<PoolStatus, String> {
    let cfg = load_config();
    let Some(binding) = cfg.pool(&uuid).cloned() else {
        return Err("尚未绑定该云池".to_string());
    };
    let base = normalize_base(&binding.server_url)?;
    let is_master = binding.is_master();
    let actor = device_actor(&cfg);
    if is_master && delete_pool {
        let token = binding.master_token.clone().unwrap_or_default();
        let resp = request(
            "DELETE",
            &format!("{base}/v1/pool/{uuid}"),
            &actor,
            &[("x-pool-master", token.as_str())],
            None,
        )?;
        if resp.status != 200 && resp.status != 404 {
            return Err(api_error("删除云池", &resp));
        }
    }
    let (affected, remapped) = release_pool_accounts(&uuid, is_master);
    finalize_release(affected, &remapped);
    update_config(|cfg| {
        cfg.pools.retain(|pool| pool.uuid != uuid);
        Ok(())
    })?;
    Ok(status())
}

// ── ping ──────────────────────────────────────────────────────────────────

/// 拼一句 ping 结论：服务端只分发，续签由各池主设备本机做，pong 里只有条目。
fn summarize_pong(written: usize) -> String {
    format!("已同步 {written} 个账号")
}

fn ping_request(cfg: &PoolConfig, base: &str, binding: &PoolBinding) -> Result<ApiResp, String> {
    let actor = device_actor(cfg);
    let extra: Vec<(&str, &str)> = match binding.master_token.as_deref() {
        Some(token) => vec![("x-pool-master", token)],
        None => vec![("x-pool-device", cfg.device_id.as_str())],
    };
    request(
        "POST",
        &format!("{base}/v1/pool/{}/ping", binding.uuid),
        &actor,
        &extra,
        Some(&json!({ "actor": actor })),
    )
}

fn apply_ping_ok(uuid: &str, body: &Value) -> Result<PoolStatus, String> {
    let items: Vec<Value> = body
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let written = apply_snapshot(uuid, &items)?;
    heal_invalid_items(uuid, &items);
    let note = summarize_pong(written);
    let (master_name, peers) = parse_directory(body);
    let _ = update_config(|cfg| {
        let device_id = cfg.device_id.clone();
        if let Some(pool) = cfg.pool_mut(uuid) {
            // 本机在该池里的备注：主设备看自己为空，从设备取目录里自己那一行
            let remark = if pool.is_master() {
                String::new()
            } else {
                peers
                    .iter()
                    .find(|peer| peer.device_id == device_id)
                    .map(|peer| peer.remark.clone())
                    .unwrap_or_default()
            };
            pool.pending = false;
            if master_name.is_some() {
                pool.master_name = master_name;
            }
            pool.remark = remark;
            pool.peers = peers;
            pool.last_sync_at = Some(now_ms());
            pool.note = Some(note.clone());
        }
        Ok(())
    });
    Ok(status())
}

/// 解绑 / 被移除：只清这个池的本机云端账号与绑定配置，不影响其它池。
/// 主设备的账号迁回「登录的账号」，从设备的账号直接删除。
fn detach_pool(uuid: &str, note: &str) -> PoolStatus {
    let Some(binding) = load_config().pools.iter().find(|pool| pool.uuid == uuid).cloned() else {
        return status();
    };
    let (affected, remapped) = release_pool_accounts(uuid, binding.is_master());
    finalize_release(affected, &remapped);
    crate::diag::log(&format!("[pool] {note}（池 {}）", pool_tag(uuid)));
    let _ = update_config(|cfg| {
        cfg.pools.retain(|pool| pool.uuid != uuid);
        Ok(())
    });
    status()
}

/// 服务端没有本机设备记录（例如池被重建 / 数据被清）：自动重新提交一次绑定申请。
fn rejoin_unregistered(cfg: &PoolConfig, uuid: &str, base: &str) -> Result<PoolStatus, String> {
    let resp = request_join(base, uuid, cfg)?;
    match join_state(&resp)? {
        JoinState::Removed => Ok(detach_pool(uuid, "已被主设备移除，本机已解除云池绑定")),
        JoinState::Pending => {
            let master_name = join_master_name(&resp.body);
            update_config(|cfg| {
                if let Some(pool) = cfg.pool_mut(uuid) {
                    pool.pending = true;
                    if master_name.is_some() {
                        pool.master_name = master_name;
                    }
                    pool.note = Some("已重新提交绑定申请，等待主设备同意".to_string());
                }
                Ok(())
            })?;
            Ok(status())
        }
        JoinState::Approved => {
            // 主设备已同意：立刻再 ping 一次把该池最新令牌拉回来
            if let Some(binding) = cfg.pool(uuid) {
                if let Ok(retry) = ping_request(cfg, base, binding) {
                    if retry.status == 200 {
                        return apply_ping_ok(uuid, &retry.body);
                    }
                }
            }
            update_config(|cfg| {
                if let Some(pool) = cfg.pool_mut(uuid) {
                    pool.pending = false;
                    pool.note = Some("已恢复与云池的连接，等待下一轮同步".to_string());
                }
                Ok(())
            })?;
            Ok(status())
        }
    }
}

/// ping 单个池（按该池角色带主 / 从凭据），处理 404 删池 / 401 待审批 / 被移除 / 未登记。
fn ping_one(uuid: &str) -> Result<PoolStatus, String> {
    let cfg = load_config();
    let Some(binding) = cfg.pool(uuid).cloned() else {
        return Ok(status());
    };
    let base = normalize_base(&binding.server_url)?;
    let resp = ping_request(&cfg, &base, &binding)?;

    match resp.status {
        200 => apply_ping_ok(uuid, &resp.body),
        404 => Ok(detach_pool(uuid, "云池已在其它设备上删除，本机已解除该池绑定")),
        401 => match json_str(&resp.body, "error") {
            "pending_approval" => {
                let master_name = join_master_name(&resp.body);
                update_config(|cfg| {
                    if let Some(pool) = cfg.pool_mut(uuid) {
                        pool.pending = true;
                        if master_name.is_some() {
                            pool.master_name = master_name;
                        }
                        pool.note = Some("等待主设备同意".to_string());
                    }
                    Ok(())
                })?;
                Ok(status())
            }
            "device_removed" => Ok(detach_pool(uuid, "已被主设备移除，本机已解除该池绑定")),
            "device_not_registered" => rejoin_unregistered(&cfg, uuid, &base),
            _ => Err(api_error("云池 ping", &resp)),
        },
        _ => Err(api_error("云池 ping", &resp)),
    }
}

/// 手动 ping 指定池（云池页每张卡片的「立即 ping」）。
pub(crate) fn sync_pool(uuid: &str) -> Result<PoolStatus, String> {
    let _guard = SYNC_LOCK
        .lock()
        .map_err(|_| "云池同步锁异常，请重启应用".to_string())?;
    if !load_config().pools.iter().any(|pool| pool.uuid == uuid) {
        return Ok(status());
    }
    ping_one(uuid)?;
    Ok(status())
}

/// 执行一轮全池 ping 并通知前端。后台线程若已有同步在跑就直接返回。
pub(crate) fn sync_and_publish(background: bool) -> Result<PoolStatus, String> {
    let _guard = if background {
        match SYNC_LOCK.try_lock() {
            Ok(guard) => guard,
            Err(_) => return Ok(status()),
        }
    } else {
        SYNC_LOCK
            .lock()
            .map_err(|_| "云池同步锁异常，请重启应用".to_string())?
    };
    let before = load_config().pools.len();
    if before == 0 {
        return Ok(status());
    }
    for uuid in load_config().pools.iter().map(|pool| pool.uuid.clone()).collect::<Vec<_>>() {
        if let Err(error) = ping_one(&uuid) {
            crate::diag::log(&format!("[pool] ping 失败（池 {}）：{error}", pool_tag(&uuid)));
        }
    }
    let status = status();
    if let Some(app) = crate::APP_HANDLE.get() {
        let _ = app.emit("pool://synced", &status);
        // 这一轮有池被移除 / 被删（绑定数变少）：对应账号已清掉，代理要按新状态重启
        if status.pools.len() < before {
            service::restart_proxy_if_running(app);
            service::spawn_startup_refresh();
            let _ = app.emit("accounts://refreshed", 1u32);
        }
    }
    Ok(status)
}

/// 后台 ping：每 2 分钟一轮（没有任何绑定池时空转，不发请求）。
pub(crate) fn spawn_sync_loop() {
    if crate::APP_HANDLE.get().is_none() {
        return; // 单测里没有 AppHandle，不启线程
    }
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(SYNC_FIRST_DELAY_SECS));
        loop {
            let _ = sync_and_publish(true);
            thread::sleep(Duration::from_secs(SYNC_INTERVAL_SECS));
        }
    });
}

// ── 主设备管理（按池） ────────────────────────────────────────────────────

fn parse_devices(body: &Value) -> CloudDevices {
    let master = body.get("master");
    let master = CloudMaster {
        device_id: master
            .and_then(|m| m.get("deviceId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        name: master
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("主设备")
            .to_string(),
    };
    let mut devices = Vec::new();
    for row in body
        .get("devices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let device_id = json_str(row, "deviceId").to_string();
        if device_id.is_empty() {
            continue;
        }
        devices.push(CloudDevice {
            device_id,
            remark: json_str(row, "remark").to_string(),
            name: {
                let name = json_str(row, "name");
                if name.is_empty() {
                    "未命名设备".to_string()
                } else {
                    name.to_string()
                }
            },
            status: {
                let status = json_str(row, "status");
                if status.is_empty() {
                    "pending".to_string()
                } else {
                    status.to_string()
                }
            },
            created_at: json_i64(row, "createdAt"),
            approved_at: json_i64(row, "approvedAt"),
            removed_at: json_i64(row, "removedAt"),
            last_seen_at: json_i64(row, "lastSeenAt"),
        });
    }
    CloudDevices { master, devices }
}

pub(crate) fn devices(uuid: String) -> Result<CloudDevices, String> {
    let cfg = load_config();
    let (base, token) = require_master(&cfg, &uuid)?;
    let actor = device_actor(&cfg);
    let resp = request(
        "GET",
        &format!("{base}/v1/pool/{uuid}/devices"),
        &actor,
        &[("x-pool-master", token.as_str())],
        None,
    )?;
    if resp.status != 200 {
        return Err(api_error("读取云池设备", &resp));
    }
    Ok(parse_devices(&resp.body))
}

fn device_action(
    uuid: String,
    device_id: String,
    action: &str,
    failure: &str,
) -> Result<CloudDevices, String> {
    let device_id = device_id.trim().to_string();
    if !valid_device_id(&device_id) {
        return Err("设备标识格式不对".to_string());
    }
    let cfg = load_config();
    let (base, token) = require_master(&cfg, &uuid)?;
    let actor = device_actor(&cfg);
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/devices/{device_id}/{action}"),
        &actor,
        &[("x-pool-master", token.as_str())],
        Some(&json!({})),
    )?;
    if resp.status != 200 {
        return Err(api_error(failure, &resp));
    }
    devices(uuid)
}

pub(crate) fn approve_device(uuid: String, device_id: String) -> Result<CloudDevices, String> {
    device_action(uuid, device_id, "approve", "同意从设备")
}

pub(crate) fn remove_device(uuid: String, device_id: String) -> Result<CloudDevices, String> {
    device_action(uuid, device_id, "remove", "移除从设备")
}

/// 主设备：给某池的一台从设备写备注（空串 = 清空）。备注随 pong 目录带回给从设备自己。
pub(crate) fn set_remark(
    uuid: String,
    device_id: String,
    remark: String,
) -> Result<CloudDevices, String> {
    let device_id = device_id.trim().to_string();
    if !valid_device_id(&device_id) {
        return Err("设备标识格式不对".to_string());
    }
    let cfg = load_config();
    let (base, token) = require_master(&cfg, &uuid)?;
    let actor = device_actor(&cfg);
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/devices/{device_id}/remark"),
        &actor,
        &[("x-pool-master", token.as_str())],
        Some(&json!({ "remark": remark.trim(), "actor": actor })),
    )?;
    if resp.status != 200 {
        return Err(api_error("保存设备备注", &resp));
    }
    devices(uuid)
}

/// 主设备：把本机新登录的账号追加进指定云池（服务端 upsert），成功后搬入该池的云端目录。
pub(crate) fn add_items(uuid: String, account_ids: Vec<String>) -> Result<PoolStatus, String> {
    let cfg = load_config();
    let (base, token) = require_master(&cfg, &uuid)?;
    let prep = prepare_upload(&account_ids)?;
    let actor = device_actor(&cfg);
    let body = json!({ "items": prep.items, "actor": actor });
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/items"),
        &actor,
        &[("x-pool-master", token.as_str())],
        Some(&body),
    )?;
    if resp.status != 200 {
        return Err(api_error("添加云端账号", &resp));
    }
    apply_local_moves(&prep.items, &prep.moves, &uuid);
    if let Err(error) = ping_one(&uuid) {
        crate::diag::log(&format!("[pool] 添加账号后的 ping 失败：{error}"));
    }
    Ok(status())
}

/// 从设备上传本机登录账号的前置校验：只允许已同意（非 pending）的从设备池。
/// 返回 `(base_url, device_id)`。
fn contribute_target(cfg: &PoolConfig, uuid: &str) -> Result<(String, String), String> {
    let Some(binding) = cfg.pool(uuid) else {
        return Err("尚未绑定该云池".to_string());
    };
    if binding.is_master() {
        return Err("主设备请在「云端管理」里添加账号".to_string());
    }
    if binding.pending {
        return Err("等待主设备同意后才能上传账号".to_string());
    }
    if !valid_device_id(&cfg.device_id) {
        return Err("本机设备标识无效，无法上传账号".to_string());
    }
    let base = normalize_base(&binding.server_url)?;
    Ok((base, cfg.device_id.clone()))
}

/// 从设备上传失败的文案：409 冲突给出具体账号，其它走通用错误。
fn contribute_failure(resp: &ApiResp) -> String {
    if resp.status == 409 && resp.body.get("error").and_then(Value::as_str) == Some("item_conflict") {
        let keys: Vec<&str> = resp
            .body
            .get("keys")
            .and_then(Value::as_array)
            .map(|keys| keys.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let detail = if keys.is_empty() {
            String::new()
        } else {
            format!("：{}", keys.join("、"))
        };
        return format!("云池里已有同名账号且令牌不同，未上传{detail}");
    }
    api_error("上传账号到云池", resp)
}

/// 从设备：把本机「登录的账号」上传到主设备的云池。
///
/// 服务端允许已同意从设备新增账号（或覆盖已标不可用的坏条目），已存在且有效的同名
/// 条目返回 409。上传成功后把本地登录目录迁入该池的云端目录（本机不再单独续签），
/// 随后 ping 一次同步整池账号；之后由主设备统一续签并上传。
pub(crate) fn contribute_items(uuid: String, account_ids: Vec<String>) -> Result<PoolStatus, String> {
    let cfg = load_config();
    let (base, device_id) = contribute_target(&cfg, &uuid)?;
    let prep = prepare_upload(&account_ids)?;
    let actor = device_actor(&cfg);
    let body = json!({ "items": prep.items, "actor": actor });
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/items"),
        &actor,
        &[("x-pool-device", device_id.as_str())],
        Some(&body),
    )?;
    if resp.status != 200 {
        return Err(contribute_failure(&resp));
    }
    apply_local_moves(&prep.items, &prep.moves, &uuid);
    if let Err(error) = ping_one(&uuid) {
        crate::diag::log(&format!("[pool] 上传账号后的 ping 失败：{error}"));
    }
    Ok(status())
}

/// 主设备：从指定池里删除一个账号（按 key），同时清掉本机该池的对应目录。
/// 从设备的账号删除请求在 `accounts::remove` 里就会被拒；这里再守一道。
pub(crate) fn remove_item(uuid: &str, key: &str) -> Result<Option<String>, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("账号标识为空".to_string());
    }
    let cfg = load_config();
    let (base, token) = require_master(&cfg, uuid)?;
    let actor = device_actor(&cfg);
    let body = json!({ "keys": [key], "actor": actor });
    let resp = request(
        "POST",
        &format!("{base}/v1/pool/{uuid}/items/remove"),
        &actor,
        &[("x-pool-master", token.as_str())],
        Some(&body),
    )?;
    if resp.status != 200 {
        return Err(api_error("从云池删除账号", &resp));
    }
    let dir = cloud_dir(uuid, key);
    let old_id = cloud_id(uuid, key);
    let mut restored = None;
    if dir.exists() {
        match accounts::restore_login_from_cloud_dir(&dir) {
            Some(new_id) => {
                if let Err(error) = prefs::migrate_account_cache(&old_id, &new_id) {
                    crate::diag::log(&format!("[pool] 迁移账号缓存失败：{error}"));
                }
                restored = Some(new_id);
            }
            None => {
                crate::diag::log(&format!(
                    "[pool] 恢复登录账号失败（池 {}）：{key} 缺少令牌",
                    pool_tag(uuid)
                ));
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
    let _ = update_config(|cfg| {
        if let Some(pool) = cfg.pool_mut(uuid) {
            pool.note = Some(format!("已从云池删除账号 {key}"));
        }
        Ok(())
    });
    Ok(restored)
}

// ── Tauri 命令 ────────────────────────────────────────────────────────────

#[tauri::command]
pub fn k2a_pool_status() -> PoolStatus {
    status()
}

#[tauri::command]
pub async fn k2a_pool_upload(
    app: tauri::AppHandle,
    account_ids: Vec<String>,
    server_url: Option<String>,
) -> Result<PoolStatus, String> {
    let result = tauri::async_runtime::spawn_blocking(move || upload(account_ids, server_url))
        .await
        .map_err(|e| format!("创建云池任务失败：{e}"))?;
    if result.is_ok() {
        // 上传把登录账号搬成了云端账号：代理若在跑要按原端口重启，并刷新模型/额度
        service::restart_proxy_if_running(&app);
        service::spawn_startup_refresh();
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

#[tauri::command]
pub async fn k2a_pool_bind(
    app: tauri::AppHandle,
    uuid: String,
    server_url: Option<String>,
) -> Result<PoolStatus, String> {
    let result = tauri::async_runtime::spawn_blocking(move || bind(uuid, server_url))
        .await
        .map_err(|e| format!("绑定云池任务失败：{e}"))?;
    if result.is_ok() {
        service::restart_proxy_if_running(&app);
        service::spawn_startup_refresh();
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

#[tauri::command]
pub async fn k2a_pool_unbind(
    app: tauri::AppHandle,
    uuid: String,
    delete_pool: bool,
) -> Result<PoolStatus, String> {
    let result = tauri::async_runtime::spawn_blocking(move || unbind(uuid, delete_pool))
        .await
        .map_err(|e| format!("解绑云池任务失败：{e}"))?;
    if result.is_ok() {
        service::restart_proxy_if_running(&app);
        service::spawn_startup_refresh();
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

#[tauri::command]
pub async fn k2a_pool_sync(app: tauri::AppHandle, uuid: String) -> Result<PoolStatus, String> {
    let target = uuid.clone();
    let result = tauri::async_runtime::spawn_blocking(move || sync_pool(&uuid))
        .await
        .map_err(|e| format!("云池同步任务失败：{e}"))?;
    if let Ok(status) = &result {
        // ping 途中发现这个池被删 / 本机被移除：该池账号已清掉，代理要按新状态重启
        if !status.pools.iter().any(|pool| pool.uuid == target) {
            service::restart_proxy_if_running(&app);
            service::spawn_startup_refresh();
        }
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

#[tauri::command]
pub async fn k2a_pool_devices(uuid: String) -> Result<CloudDevices, String> {
    tauri::async_runtime::spawn_blocking(move || devices(uuid))
        .await
        .map_err(|e| format!("读取云池设备任务失败：{e}"))?
}

#[tauri::command]
pub async fn k2a_pool_approve_device(
    uuid: String,
    device_id: String,
) -> Result<CloudDevices, String> {
    tauri::async_runtime::spawn_blocking(move || approve_device(uuid, device_id))
        .await
        .map_err(|e| format!("同意从设备任务失败：{e}"))?
}

#[tauri::command]
pub async fn k2a_pool_remove_device(
    uuid: String,
    device_id: String,
) -> Result<CloudDevices, String> {
    tauri::async_runtime::spawn_blocking(move || remove_device(uuid, device_id))
        .await
        .map_err(|e| format!("移除从设备任务失败：{e}"))?
}

#[tauri::command]
pub async fn k2a_pool_set_remark(
    uuid: String,
    device_id: String,
    remark: String,
) -> Result<CloudDevices, String> {
    tauri::async_runtime::spawn_blocking(move || set_remark(uuid, device_id, remark))
        .await
        .map_err(|e| format!("保存设备备注任务失败：{e}"))?
}

#[tauri::command]
pub async fn k2a_pool_add_items(
    app: tauri::AppHandle,
    uuid: String,
    account_ids: Vec<String>,
) -> Result<PoolStatus, String> {
    let result = tauri::async_runtime::spawn_blocking(move || add_items(uuid, account_ids))
        .await
        .map_err(|e| format!("添加云端账号任务失败：{e}"))?;
    if result.is_ok() {
        service::restart_proxy_if_running(&app);
        service::spawn_startup_refresh();
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

#[tauri::command]
pub async fn k2a_pool_contribute_items(
    app: tauri::AppHandle,
    uuid: String,
    account_ids: Vec<String>,
) -> Result<PoolStatus, String> {
    let result = tauri::async_runtime::spawn_blocking(move || contribute_items(uuid, account_ids))
        .await
        .map_err(|e| format!("上传账号到云池任务失败：{e}"))?;
    if result.is_ok() {
        service::restart_proxy_if_running(&app);
        service::spawn_startup_refresh();
        let _ = app.emit("accounts://refreshed", 1u32);
    }
    result
}

// ── 测试 ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape_is_validated() {
        assert!(is_uuid("3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab"));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("3f2c1a9e-7b4d-4c1e-9a2b-0123456789a"));
        assert!(!is_uuid("zzzzzzzz-7b4d-4c1e-9a2b-0123456789ab"));
    }

    #[test]
    fn base_url_requires_http_scheme() {
        assert_eq!(normalize_base(" http://127.0.0.1:8787/ ").unwrap(), "http://127.0.0.1:8787");
        assert!(normalize_base("127.0.0.1:8787").is_err());
        assert!(normalize_base("").is_err());
    }

    #[test]
    fn default_server_is_remote_domain_and_legacy_loopback_is_upgraded() {
        assert_eq!(DEFAULT_SERVER, "https://kiro-pool.sloan.dpdns.org");
        assert!(normalize_base(DEFAULT_SERVER).is_ok());
        let mut cfg = PoolConfig::default();
        assert_eq!(cfg.server_url, DEFAULT_SERVER);

        // 旧版内置回环默认值升级为远端域名
        cfg.server_url = LEGACY_DEFAULT_SERVER.to_string();
        assert!(normalize_default_server(&mut cfg));
        assert_eq!(cfg.server_url, DEFAULT_SERVER);

        // 空值补远端域名
        cfg.server_url = String::new();
        assert!(normalize_default_server(&mut cfg));
        assert_eq!(cfg.server_url, DEFAULT_SERVER);

        // 用户显式填写的其它地址保持不动
        cfg.server_url = "http://10.0.0.2:8787".to_string();
        assert!(!normalize_default_server(&mut cfg));
        assert_eq!(cfg.server_url, "http://10.0.0.2:8787");
    }

    #[test]
    fn key_hash_is_stable_and_short() {
        let a = key_hash("alice@example.com");
        assert_eq!(a, key_hash("alice@example.com"));
        assert_eq!(a.len(), 12);
        assert_ne!(a, key_hash("bob@example.com"));
    }

    #[test]
    fn pool_tag_separates_pools_and_cloud_id_is_pool_scoped() {
        let a = "3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab";
        let b = "9d1e2f3a-4b5c-4d6e-8f70-112233445566";
        assert_eq!(pool_tag(a).len(), 12);
        assert_eq!(pool_tag(a), pool_tag(a));
        assert_ne!(pool_tag(a), pool_tag(b));
        assert_eq!(cloud_id(a, "alice@example.com"), format!("cloud:{}:{}", pool_tag(a), key_hash("alice@example.com")));
        assert_ne!(cloud_id(a, "alice@example.com"), cloud_id(b, "alice@example.com"));
    }

    #[test]
    fn binding_role_depends_on_master_token() {
        let mut binding = PoolBinding::default();
        assert_eq!(binding.role(), "slave");
        assert!(!binding.is_master());
        binding.master_token = Some("token".to_string());
        assert_eq!(binding.role(), "master");
        assert!(binding.is_master());
    }

    #[test]
    fn legacy_single_pool_config_is_folded_into_pools() {
        let mut value = json!({
            "serverUrl": "http://10.0.0.2:8787",
            "deviceId": "dev1",
            "deviceName": "书房",
            "uuid": "3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab",
            "masterToken": "mt",
            "pending": false,
            "masterName": null,
            "remark": "r",
            "peers": [{ "deviceId": "d2", "name": "公司", "remark": "同事", "role": "device" }],
            "lastSyncAt": 123,
            "note": "已同步 1 个账号"
        });
        assert!(migrate_legacy_config(&mut value));
        assert!(value.get("uuid").is_none());
        assert!(value.get("masterToken").is_none());
        let cfg: PoolConfig = serde_json::from_value(value).unwrap();
        assert_eq!(cfg.pools.len(), 1);
        let pool = &cfg.pools[0];
        assert_eq!(pool.uuid, "3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab");
        assert_eq!(pool.server_url, "http://10.0.0.2:8787");
        assert_eq!(pool.master_token.as_deref(), Some("mt"));
        assert_eq!(pool.remark, "r");
        assert_eq!(pool.peers.len(), 1);
        assert_eq!(pool.last_sync_at, Some(123));
        assert_eq!(cfg.device_id, "dev1");
        // 已经是多池结构时不动
        let mut modern = json!({ "pools": [] });
        assert!(!migrate_legacy_config(&mut modern));
    }

    #[test]
    fn legacy_unbound_config_gets_empty_pools() {
        let mut value = json!({ "serverUrl": "http://127.0.0.1:8787", "uuid": null });
        assert!(migrate_legacy_config(&mut value));
        let cfg: PoolConfig = serde_json::from_value(value).unwrap();
        assert!(cfg.pools.is_empty());
        assert_eq!(cfg.server_url, "http://127.0.0.1:8787");
    }

    #[test]
    fn pool_config_reads_old_binding_without_new_fields() {
        let cfg: PoolConfig = serde_json::from_str(
            r#"{"serverUrl":"http://127.0.0.1:8787","pools":[{"uuid":"x","masterToken":"t"}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.pools.len(), 1);
        let pool = &cfg.pools[0];
        // 缺失的字段按新默认补齐：云池服务地址默认是远端域名
        assert_eq!(pool.server_url, DEFAULT_SERVER);
        assert!(!pool.pending);
        assert_eq!(pool.master_name, None);
        assert_eq!(pool.remark, "");
        assert!(pool.peers.is_empty());
    }

    #[test]
    fn device_id_rejects_unsafe_characters() {
        assert!(valid_device_id("abc123"));
        assert!(valid_device_id("host-name.local:1"));
        assert!(!valid_device_id(""));
        assert!(!valid_device_id("a/b"));
        assert!(!valid_device_id("a b"));
        assert!(!valid_device_id(&"x".repeat(129)));
    }

    #[test]
    fn parse_devices_reads_master_and_member_rows() {
        let body = json!({
            "master": { "deviceId": "m1", "name": "主 Mac" },
            "devices": [
                { "deviceId": "d1", "name": "书房", "remark": "张三的 MacBook", "status": "pending", "createdAt": 100 },
                { "deviceId": "d2", "name": "公司", "status": "approved", "approvedAt": 200, "lastSeenAt": 300 },
                { "name": "缺 id 的行会被跳过" }
            ]
        });
        let parsed = parse_devices(&body);
        assert_eq!(parsed.master.device_id.as_deref(), Some("m1"));
        assert_eq!(parsed.master.name, "主 Mac");
        assert_eq!(parsed.devices.len(), 2);
        assert_eq!(parsed.devices[0].status, "pending");
        assert_eq!(parsed.devices[0].remark, "张三的 MacBook");
        assert_eq!(parsed.devices[1].remark, "");
        assert_eq!(parsed.devices[1].approved_at, Some(200));
        assert_eq!(parsed.devices[1].last_seen_at, Some(300));
        assert_eq!(parsed.devices[0].last_seen_at, None);
    }

    #[test]
    fn parse_directory_reads_master_rows_and_remarks() {
        let body = json!({
            "master": { "deviceId": "m1", "name": "主 Mac" },
            "devices": [
                { "deviceId": "m1", "name": "主 Mac", "remark": "", "role": "master" },
                { "deviceId": "d2", "name": "公司", "remark": "张三的机器", "role": "device" },
                { "name": "缺 id 的行会被跳过" }
            ]
        });
        let (master, peers) = parse_directory(&body);
        assert_eq!(master.as_deref(), Some("主 Mac"));
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].role, "master");
        assert_eq!(peers[1].remark, "张三的机器");
        assert_eq!(peers[1].role, "device");
    }

    #[test]
    fn dir_pool_uuid_reads_meta_pool_field() {
        let dir = std::env::temp_dir().join(format!(
            "k2a-pool-meta-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(META_FILE),
            serde_json::to_vec(&json!({ "poolKey": "alice@example.com" })).unwrap(),
        )
        .unwrap();
        assert_eq!(dir_pool_uuid(&dir), None);

        fs::write(
            dir.join(META_FILE),
            serde_json::to_vec(&json!({
                "poolUuid": "3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab",
                "poolKey": "alice@example.com"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            dir_pool_uuid(&dir).as_deref(),
            Some("3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pong_summary_counts_written_accounts() {
        assert_eq!(summarize_pong(5), "已同步 5 个账号");
        assert_eq!(summarize_pong(0), "已同步 0 个账号");
    }

    #[test]
    fn item_access_token_prefers_flat_then_nested() {
        assert_eq!(item_access_token(&json!({ "access_token": "AT-flat" })), "AT-flat");
        assert_eq!(
            item_access_token(&json!({ "token": { "accessToken": "AT-nested" } })),
            "AT-nested"
        );
        assert_eq!(
            item_access_token(&json!({ "access_token": "AT-flat", "token": { "accessToken": "AT-nested" } })),
            "AT-flat"
        );
        assert_eq!(item_access_token(&json!({})), "");
    }

    #[test]
    fn set_meta_invalid_marks_and_clears_without_losing_fields() {
        let dir = std::env::temp_dir().join(format!(
            "k2a-pool-meta-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(META_FILE),
            serde_json::to_vec(&json!({
                "createdAtMs": 1,
                "poolUuid": "pool-a",
                "poolKey": "alice@example.com",
                "label": "Alice"
            }))
            .unwrap(),
        )
        .unwrap();

        set_meta_invalid(&dir, true, Some(12345));
        let meta = read_json_file(&dir.join(META_FILE)).unwrap();
        assert_eq!(meta["invalid"], true);
        assert_eq!(meta["invalidAt"], 12345);
        assert_eq!(meta["poolKey"], "alice@example.com");
        assert_eq!(meta["poolUuid"], "pool-a");
        assert_eq!(meta["createdAtMs"], 1);

        set_meta_invalid(&dir, false, None);
        let meta = read_json_file(&dir.join(META_FILE)).unwrap();
        assert_eq!(meta["invalid"], false);
        assert!(meta["invalidAt"].is_null());
        assert_eq!(meta["poolKey"], "alice@example.com");

        // 目录里没有 meta 时静默跳过，不创建文件
        let empty = dir.join("missing");
        fs::create_dir_all(&empty).unwrap();
        set_meta_invalid(&empty, true, Some(1));
        assert!(!empty.join(META_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_newer_token_compares_expiry_only() {
        let early = json!({ "expiresAt": "2026-12-23T08:00:00.000Z" });
        let late = json!({ "expiresAt": "2026-12-23T09:00:00.000Z" });
        let none = json!({});
        assert!(is_newer_token(&late, &early));
        assert!(!is_newer_token(&early, &late));
        assert!(!is_newer_token(&late, &late));
        assert!(!is_newer_token(&late, &none));
        assert!(!is_newer_token(&none, &late));
    }

    #[test]
    fn item_from_cloud_dir_reads_token_meta_and_registration() {
        let dir = std::env::temp_dir().join(format!(
            "k2a-pool-item-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(TOKEN_FILE),
            serde_json::to_vec(&json!({
                "accessToken": "AT-9",
                "refreshToken": "RT-9",
                "expiresAt": "2026-12-23T09:00:00.000Z",
                "clientIdHash": "ab12cd34",
                "cachePath": "/tmp/whatever.json"
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("ab12cd34.json"),
            serde_json::to_vec(&json!({ "clientId": "cid", "clientSecret": "csecret" })).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join(META_FILE),
            serde_json::to_vec(&json!({
                "poolUuid": "pool-a",
                "poolKey": "alice@example.com",
                "label": "Alice",
                "email": "alice@example.com",
                "createdAtMs": 1
            }))
            .unwrap(),
        )
        .unwrap();

        let item = item_from_cloud_dir(&dir).unwrap();
        assert_eq!(item["key"], "alice@example.com");
        assert_eq!(item["label"], "Alice");
        assert_eq!(item["email"], "alice@example.com");
        assert_eq!(item["token"]["accessToken"], "AT-9");
        assert_eq!(item["token"]["refreshToken"], "RT-9");
        assert!(item["token"].get("cachePath").is_none());
        assert_eq!(item["registration"]["clientId"], "cid");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn contribute_target_only_allows_approved_slave_pool() {
        let uuid = "3f2c1a9e-7b4d-4c1e-9a2b-0123456789ab";
        let mut cfg = PoolConfig::default();
        assert!(contribute_target(&cfg, uuid).unwrap_err().contains("尚未绑定"));

        let binding = PoolBinding {
            uuid: uuid.to_string(),
            server_url: DEFAULT_SERVER.to_string(),
            pending: true,
            ..Default::default()
        };
        cfg.pools.push(binding);
        assert!(contribute_target(&cfg, uuid).unwrap_err().contains("等待主设备同意"));

        // 主设备池不走从设备上传入口
        cfg.pools[0].pending = false;
        cfg.pools[0].master_token = Some("mt".to_string());
        assert!(contribute_target(&cfg, uuid).unwrap_err().contains("主设备"));

        // 已同意的从设备池但本机 device_id 非法 → 拒绝
        cfg.pools[0].master_token = None;
        cfg.device_id = "bad id".to_string();
        assert!(contribute_target(&cfg, uuid).unwrap_err().contains("设备标识"));

        cfg.device_id = "dev-b".to_string();
        let (base, device) = contribute_target(&cfg, uuid).unwrap();
        assert_eq!(base, DEFAULT_SERVER);
        assert_eq!(device, "dev-b");
    }

    #[test]
    fn contribute_failure_maps_conflict_with_keys() {
        let conflict = ApiResp {
            status: 409,
            body: json!({ "error": "item_conflict", "keys": ["alice@example.com", "bob@corp.example"] }),
        };
        let message = contribute_failure(&conflict);
        assert!(message.contains("同名账号"));
        assert!(message.contains("alice@example.com"));
        assert!(message.contains("bob@corp.example"));

        let denied = ApiResp {
            status: 401,
            body: json!({ "error": "device_removed" }),
        };
        assert!(contribute_failure(&denied).contains("HTTP 401"));
    }

    #[test]
    fn only_login_accounts_are_uploadable() {
        assert!(ensure_uploadable_source(AccountSource::Login).is_ok());
        for source in [AccountSource::Cli, AccountSource::Desktop, AccountSource::Cloud] {
            assert!(ensure_uploadable_source(source).is_err());
        }
    }
}
