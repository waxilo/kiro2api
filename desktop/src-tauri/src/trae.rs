//! Trae 自定义模型接入：读取本机 Trae 的登录态，调用 Trae 云端接口管理指向本应用的模型。
//!
//! Trae 的自定义模型存在账号云端配置里（本地 state.vscdb 只是缓存、启动会被云端覆盖），
//! 所以「接入」不是写本地文件，而是带 Trae 登录态调它的模型管理接口：
//!   * 列出：`POST {host}/api/ide/v1/get_detail_param`（chat 的自定义模型；按密钥认出本应用的条目）
//!   * 添加：`POST {host}/api/ide/v1/add_custom_model`
//!   * 更新 / 删除：`POST {host}/api/ide/v1/update_custom_model`（`action: update | delete`）
//!
//! 登录态存在 `storage.json` 的 `iCubeAuthInfo://<provider>`，格式是 Trae 客户端写死的
//! 加密信封（AES-128-CBC，密钥由密文前缀派生）；模型密钥以 AES-256-GCM 加密后提交。
//! 两套格式常量都取自 Trae 客户端本身 —— 接口非官方，Trae 升级后可能失效。
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha512};

use crate::kiro::{build_access, current_api_key, KiroProxyState};

/// 我们写入的自定义模型 provider（OpenAI Chat Completions 兼容）。
const PROVIDER: &str = "custom_openai_compatible";
/// 模型密钥加密的 AAD（Trae 客户端固定值）。
const KEY_AAD: &[u8] = b"1741255278";
/// 允许携带 Trae 登录态访问的服务端白名单（来自 Trae 客户端的 region 表）。
const TRUSTED_HOSTS: &[&str] = &[
    "https://trae-api-cn.mchost.guru",
    "https://core-normal.trae.ai",
    "https://coresg-normal.trae.ai",
    "https://coreva-normal.trae.ai",
    "https://core-normal.traeapi.us",
    "https://core-normal.traeapiusds.us",
];
/// 本机可能安装的 Trae 版本（应用目录名与用户数据目录名一致）。
const APP_NAMES: &[&str] = &["Trae CN", "Trae", "TRAE SOLO CN"];

/// Trae 里一条指向本应用的自定义模型。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeEntry {
    pub model: String,
    pub remote_id: u64,
    pub base_url: String,
}

/// `k2a_trae_scan` 的返回。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraeScan {
    pub installed: bool,
    pub logged_in: bool,
    pub entries: Vec<TraeEntry>,
    pub error: Option<String>,
}

/// 远端一条自定义模型（只保留接入判断需要的字段）。
#[derive(Debug, Clone)]
struct RemoteModel {
    id: u64,
    name: String,
    provider: String,
    /// 解密后的模型密钥；解不开说明不是这个客户端写的格式，视为不匹配。
    key: Option<String>,
    base_url: String,
}

// ── 模型密钥：AES-256-GCM（Trae 客户端要求的存储格式） ─────────────────────

fn model_key_cipher() -> Aes256Gcm {
    // 格式常量（非账号密钥）：客户端把固定 32 字节按前 8 字节异或后派生 AES-256 key。
    let mut key = *b"f4gh7jk9lkln0qs2tuxyjk9ln0qs2tu5";
    for (byte, mask) in key[..8].iter_mut().zip(b"qs2tu5vw") {
        *byte ^= mask;
    }
    Aes256Gcm::new_from_slice(&key).expect("AES-256 key length is fixed")
}

/// 按 Trae 客户端格式加密模型密钥：base64(nonce(12) || 密文+tag)。
fn encode_model_key(api_key: &str) -> String {
    let random = *uuid::Uuid::new_v4().as_bytes();
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&random[..12]);
    let cipher = model_key_cipher();
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: api_key.trim().as_bytes(),
                aad: KEY_AAD,
            },
        )
        .expect("AES-GCM encryption with a 12-byte nonce cannot fail");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ciphertext);
    BASE64.encode(out)
}

/// 解密 Trae 已存的模型密钥；格式不认识或密钥不是本客户端写的时返回 None。
fn decode_model_key(encoded: &str) -> Option<String> {
    let bytes = BASE64.decode(encoded).ok()?;
    if bytes.len() < 28 {
        return None;
    }
    let (nonce, ciphertext) = bytes.split_at(12);
    let clear = model_key_cipher()
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: KEY_AAD,
            },
        )
        .ok()?;
    String::from_utf8(clear).ok()
}

// ── 登录态：storage.json 的加密信封（AES-128-CBC，格式常量来自 Trae 客户端） ──

/// 客户端 `byteCrypto` 的 4 组派生盐值（公开格式常量，非账号密钥）。
const AUTH_SALTS: [[u8; 64]; 4] = [
    [
        191, 192, 216, 250, 122, 246, 220, 97, 31, 254, 98, 27, 8, 72, 71, 176, 135, 99, 96, 18,
        127, 101, 203, 104, 211, 102, 191, 125, 37, 72, 150, 156, 51, 229, 121, 35, 17, 153, 141,
        177, 110, 131, 150, 128, 172, 255, 254, 6, 18, 140, 55, 62, 236, 249, 135, 64, 135, 12,
        117, 4, 89, 149, 168, 209,
    ],
    [
        246, 204, 26, 232, 232, 70, 129, 109, 223, 146, 169, 242, 23, 241, 105, 145, 50, 196, 165,
        42, 254, 120, 3, 54, 244, 207, 209, 85, 53, 6, 138, 106, 175, 148, 31, 204, 186, 186, 165,
        182, 87, 142, 49, 10, 39, 110, 26, 154, 86, 56, 173, 125, 18, 64, 198, 225, 99, 99, 83, 82,
        191, 134, 76, 170,
    ],
    [
        82, 9, 106, 213, 48, 54, 165, 56, 191, 64, 163, 158, 129, 243, 215, 251, 124, 227, 57, 130,
        155, 47, 255, 135, 52, 142, 67, 68, 196, 222, 233, 203, 84, 123, 148, 50, 166, 194, 35, 61,
        238, 76, 149, 11, 66, 250, 195, 78, 8, 46, 161, 102, 40, 217, 36, 178, 118, 91, 162, 73,
        109, 139, 209, 37,
    ],
    [
        31, 221, 168, 51, 136, 7, 199, 49, 177, 18, 16, 89, 39, 128, 236, 95, 96, 81, 127, 169, 25,
        181, 74, 13, 45, 229, 122, 159, 147, 201, 156, 239, 160, 224, 59, 77, 174, 42, 245, 176,
        200, 235, 187, 60, 131, 83, 153, 97, 23, 43, 4, 126, 186, 119, 214, 38, 225, 105, 20, 99,
        85, 33, 12, 125,
    ],
];

fn decode_auth(encoded: &str) -> Result<Value, String> {
    const UNSUPPORTED: &str = "此 Trae 版本的登录存储格式暂不支持，请在 Trae 中手动配置自定义模型";
    let encrypted = BASE64.decode(encoded).map_err(|_| UNSUPPORTED.to_string())?;
    if encrypted.len() < 54 {
        return Err(UNSUPPORTED.to_string());
    }
    // 前缀区分两套版本：`[116,99,5,16,0,0]` 变体取后一组盐，`[18,57,32,32,2,3]` 取前一组。
    let offset = match &encrypted[..6] {
        [116, 99, 5, 16, 0, 0] => 2,
        [18, 57, 32, 32, 2, 3] => 0,
        _ => return Err(UNSUPPORTED.to_string()),
    };
    let mut hash = Sha512::new();
    hash.update(Sha512::digest(&encrypted[6..38]));
    hash.update(std::array::from_fn::<u8, 64, _>(|i| {
        AUTH_SALTS[offset][i] ^ AUTH_SALTS[offset + 1][i]
    }));
    let material = hash.finalize();
    let mut buffer = encrypted[38..].to_vec();
    let mut decryptor =
        cbc::Decryptor::<aes::Aes128>::new_from_slices(&material[..16], &material[16..32])
            .map_err(|_| UNSUPPORTED.to_string())?;
    let clear = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| UNSUPPORTED.to_string())?;
    // 明文 = sha512(正文) || 正文（64 字节目录），校验不过说明不是这套格式。
    if clear.len() < 64 || clear[..64] != Sha512::digest(&clear[64..])[..] {
        return Err(UNSUPPORTED.to_string());
    }
    serde_json::from_slice(&clear[64..]).map_err(|_| UNSUPPORTED.to_string())
}

// ── 本机环境探测 ────────────────────────────────────────────────────────────

struct TraeEnv {
    product: Value,
    storage_path: PathBuf,
}

/// 本机已安装（product.json 存在且格式认识）的 Trae 环境，按 APP_NAMES 顺序。
fn detected_envs() -> Vec<TraeEnv> {
    let mut envs = Vec::new();
    for (product_path, storage_path) in candidate_paths() {
        let Ok(bytes) = std::fs::read(&product_path) else {
            continue;
        };
        let Ok(product) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if product
            .pointer("/bootConfig/agent/trae")
            .and_then(Value::as_object)
            .is_none()
        {
            continue;
        }
        envs.push(TraeEnv {
            product,
            storage_path,
        });
    }
    envs
}

fn candidate_paths() -> Vec<(PathBuf, PathBuf)> {
    let mut list = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let (Some(local), Some(roaming)) = (dirs::data_local_dir(), dirs::data_dir()) else {
            return list;
        };
        for app in APP_NAMES {
            list.push((
                local
                    .join("Programs")
                    .join(app)
                    .join("resources/app/product.json"),
                roaming.join(app).join("User/globalStorage/storage.json"),
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let Some(data) = dirs::data_dir() else {
            return list;
        };
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join("Applications"));
        }
        for app in APP_NAMES {
            for root in &roots {
                list.push((
                    root.join(format!("{app}.app"))
                        .join("Contents/Resources/app/product.json"),
                    data.join(app).join("User/globalStorage/storage.json"),
                ));
            }
        }
    }
    list
}

// ── 会话 ────────────────────────────────────────────────────────────────────

struct Session {
    host: String,
    token: String,
    app_id: String,
    client: reqwest::Client,
}

impl Session {
    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let url = format!("{}{path}", self.host);
        let response = self
            .client
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Cloud-IDE-JWT {}", self.token),
            )
            .header("X-App-Id", &self.app_id)
            .json(body)
            .send()
            .await
            .map_err(|error| format!("连接 Trae 服务失败：{error}"))?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err("Trae 登录已失效，请在 Trae 中重新登录后重试".to_string());
        }
        if !status.is_success() {
            return Err(format!("Trae 服务返回异常（状态码 {}）", status.as_u16()));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| "Trae 返回了无法解析的响应".to_string())?;
        if let Some(code) = value
            .get("code")
            .and_then(Value::as_i64)
            .filter(|code| *code != 0)
        {
            // 不回显响应正文：里面可能带请求字段（含模型密钥）
            return Err(format!("Trae 拒绝了请求（错误码 {code}）"));
        }
        Ok(value)
    }
}

fn trusted_host(host: &str) -> bool {
    TRUSTED_HOSTS.contains(&host)
}

fn load_session(env: &TraeEnv) -> Result<Session, String> {
    let product = &env.product;
    let provider = product
        .pointer("/iCubeApp/nativeAppConfig/authProviderId")
        .and_then(Value::as_str)
        .ok_or_else(|| "此 Trae 版本的登录配置格式暂不支持".to_string())?;
    let storage_text = std::fs::read(&env.storage_path)
        .map_err(|_| "请先打开并登录 Trae，再回到这里重试".to_string())?;
    let storage: Value = serde_json::from_slice(&storage_text)
        .map_err(|_| "Trae 登录信息文件无法解析".to_string())?;
    let encoded = storage
        .get(format!("iCubeAuthInfo://{provider}"))
        .and_then(Value::as_str)
        .ok_or_else(|| "请先打开并登录 Trae，再回到这里重试".to_string())?;
    let auth = decode_auth(encoded)?;
    let region = auth
        .pointer("/userRegion/_aiRegion")
        .or_else(|| auth.pointer("/account/uidRegion"))
        .or_else(|| auth.get("aiRegion"))
        .and_then(Value::as_str)
        .unwrap_or("normal");
    let endpoints = product
        .pointer("/bootConfig/agent/trae")
        .ok_or_else(|| "Trae 模型服务配置缺失".to_string())?;
    let host = endpoints
        .get(region)
        .or_else(|| endpoints.get("normal"))
        .and_then(Value::as_str)
        .filter(|host| trusted_host(host))
        .ok_or_else(|| "Trae 模型服务地址不在受信列表，未发送登录凭据".to_string())?;
    let app_id = product
        .pointer("/bootConfig/agent/appId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Trae 应用标识缺失".to_string())?;
    let token = auth
        .get("token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "请先打开并登录 Trae，再回到这里重试".to_string())?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法创建 Trae 请求客户端".to_string())?;
    Ok(Session {
        host: host.to_string(),
        token: token.to_string(),
        app_id: app_id.to_string(),
        client,
    })
}

/// 找到第一个已登录的 Trae；找不到时给出提示文案。
fn active_session() -> Result<Session, String> {
    let envs = detected_envs();
    if envs.is_empty() {
        return Err("未找到 Trae（Trae CN / Trae 国际版）".to_string());
    }
    let mut first_error = None;
    for env in &envs {
        match load_session(env) {
            Ok(session) => return Ok(session),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    Err(first_error.unwrap_or_else(|| "请先打开并登录 Trae，再回到这里重试".to_string()))
}

// ── 模型列表与匹配 ──────────────────────────────────────────────────────────

async fn fetch_remote(session: &Session) -> Result<Vec<RemoteModel>, String> {
    let value = session
        .post(
            "/api/ide/v1/get_detail_param",
            &json!({"function": "chat", "show_custom_model": true, "need_prompt": false}),
        )
        .await?;
    parse_remote(&value)
}

fn parse_remote(value: &Value) -> Result<Vec<RemoteModel>, String> {
    let configs = value
        .get("config_info_list")
        .and_then(Value::as_array)
        .ok_or_else(|| "Trae 返回的模型列表格式不受支持".to_string())?;
    let mut out = Vec::new();
    for config in configs {
        let Some(models) = config.get("model_detail_list").and_then(Value::as_array) else {
            continue;
        };
        for model in models {
            let custom = &model["custom_config"];
            let id = custom
                .get("custom_model_id")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            let Some(id) = id.filter(|id| *id != 0) else {
                continue;
            };
            let Some(name) = model.get("model_name").and_then(Value::as_str) else {
                continue;
            };
            out.push(RemoteModel {
                id,
                name: name.to_string(),
                provider: model
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                key: custom
                    .get("ak")
                    .and_then(Value::as_str)
                    .and_then(decode_model_key),
                base_url: custom
                    .get("base_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    Ok(out)
}

/// 本应用在 Trae 里的条目：模型密钥解出来就是当前代理密钥。
fn select_ours(remote: &[RemoteModel], api_key: Option<&str>) -> Vec<TraeEntry> {
    let Some(api_key) = api_key.map(str::trim).filter(|key| !key.is_empty()) else {
        return Vec::new();
    };
    remote
        .iter()
        .filter(|model| model.key.as_deref() == Some(api_key))
        .map(|model| TraeEntry {
            model: model.name.clone(),
            remote_id: model.id,
            base_url: model.base_url.clone(),
        })
        .collect()
}

// ── 扫描 / 应用 / 取消接入 ──────────────────────────────────────────────────

async fn scan_inner(api_key: Option<&str>) -> TraeScan {
    let envs = detected_envs();
    if envs.is_empty() {
        return TraeScan::default();
    }
    let mut not_logged_error = None;
    for env in &envs {
        match load_session(env) {
            Ok(session) => {
                return match fetch_remote(&session).await {
                    Ok(remote) => TraeScan {
                        installed: true,
                        logged_in: true,
                        entries: select_ours(&remote, api_key),
                        error: None,
                    },
                    Err(error) => TraeScan {
                        installed: true,
                        logged_in: true,
                        entries: Vec::new(),
                        error: Some(error),
                    },
                };
            }
            Err(error) => {
                if not_logged_error.is_none() {
                    not_logged_error = Some(error);
                }
            }
        }
    }
    TraeScan {
        installed: true,
        logged_in: false,
        entries: Vec::new(),
        error: not_logged_error,
    }
}

fn add_body(model: &str, endpoint: &str, encrypted_key: &str) -> Value {
    let display: String = format!("kiro2api · {model}").chars().take(64).collect();
    json!({
        "model_name": model,
        "provider": PROVIDER,
        "is_custom": true,
        "ak": encrypted_key,
        "auth_type": 0,
        "base_url": endpoint,
        "display_name": display,
        "config_detail": {
            "multimodal": false,
            "model_hyper_params": { "thinking_enable": 0 },
            "max_turn": 500
        }
    })
}

/// 让 Trae 里的本应用条目与 `models` 一致：缺的添加、连接参数不同的更新、未勾选的删除。
async fn apply_inner(endpoint: &str, api_key: &str, models: &[String]) -> Result<(), String> {
    let session = active_session()?;
    let remote = fetch_remote(&session).await?;
    let encrypted = encode_model_key(api_key);
    let ours = select_ours(&remote, Some(api_key));
    let desired: Vec<String> = {
        let mut list: Vec<String> = models
            .iter()
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty())
            .collect();
        list.sort();
        list.dedup();
        list
    };

    // 1) 删除：本应用条目里不在勾选集合中的
    for entry in &ours {
        if !desired.contains(&entry.model) {
            session
                .post(
                    "/api/ide/v1/update_custom_model",
                    &json!({"action": "delete", "id": entry.remote_id}),
                )
                .await?;
        }
    }

    // 2) 添加 / 更新
    for model in &desired {
        let existing = ours.iter().find(|entry| &entry.model == model);
        if let Some(entry) = existing {
            if entry.base_url == endpoint {
                let provider_ok = remote
                    .iter()
                    .any(|item| item.id == entry.remote_id && item.provider == PROVIDER);
                if provider_ok {
                    continue; // 已是最新
                }
            }
            session
                .post(
                    "/api/ide/v1/update_custom_model",
                    &json!({
                        "action": "update",
                        "id": entry.remote_id,
                        "ak": encrypted,
                        "base_url": endpoint,
                        "auth_type": 0
                    }),
                )
                .await?;
            continue;
        }
        // 远端已有同名但不属于本应用的条目：不抢，明确告诉用户先处理
        if remote.iter().any(|item| &item.name == model && item.key.as_deref() != Some(api_key)) {
            return Err(format!(
                "Trae 里已有名为「{model}」的自定义模型，请先在 Trae 中移除或改名后重试"
            ));
        }
        session
            .post("/api/ide/v1/add_custom_model", &add_body(model, endpoint, &encrypted))
            .await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn k2a_trae_scan(state: tauri::State<'_, KiroProxyState>) -> Result<TraeScan, String> {
    let api_key = current_api_key(&state);
    Ok(scan_inner(api_key.as_deref()).await)
}

#[tauri::command]
pub async fn k2a_trae_apply(
    state: tauri::State<'_, KiroProxyState>,
    models: Vec<String>,
) -> Result<TraeScan, String> {
    let access = build_access(&state);
    let api_key = current_api_key(&state)
        .ok_or_else(|| "还没有代理密钥，请先启动一次代理生成密钥".to_string())?;
    if access.openai_base_url.is_empty() {
        return Err("无法确定本应用的 OpenAI 接入地址".to_string());
    }
    let endpoint = format!(
        "{}/chat/completions",
        access.openai_base_url.trim_end_matches('/')
    );
    apply_inner(&endpoint, &api_key, &models).await?;
    Ok(scan_inner(Some(&api_key)).await)
}

#[tauri::command]
pub async fn k2a_trae_remove(
    state: tauri::State<'_, KiroProxyState>,
) -> Result<TraeScan, String> {
    let access = build_access(&state);
    let api_key = current_api_key(&state)
        .ok_or_else(|| "还没有代理密钥，请先启动一次代理生成密钥".to_string())?;
    let endpoint = format!(
        "{}/chat/completions",
        access.openai_base_url.trim_end_matches('/')
    );
    apply_inner(&endpoint, &api_key, &[]).await?;
    Ok(scan_inner(Some(&api_key)).await)
}

/// 测试用：按 Trae 客户端算法把 JSON 编成登录信封（与 `decode_auth` 互逆）。
#[cfg(test)]
fn encode_auth(auth: &Value, variant: u8) -> String {
    let (prefix, offset): ([u8; 6], usize) = match variant {
        0 => ([18, 57, 32, 32, 2, 3], 0),
        _ => ([116, 99, 5, 16, 0, 0], 2),
    };
    let body = serde_json::to_vec(auth).unwrap();
    let mut clear = Sha512::digest(&body).to_vec();
    clear.extend_from_slice(&body);
    let sealed_marker = [1u8; 32];
    let mut hash = Sha512::new();
    hash.update(Sha512::digest(sealed_marker));
    hash.update(std::array::from_fn::<u8, 64, _>(|i| {
        AUTH_SALTS[offset][i] ^ AUTH_SALTS[offset + 1][i]
    }));
    let material = hash.finalize();
    let mut buffer = clear;
    let msg_len = buffer.len();
    buffer.resize(msg_len + 16, 0);
    let mut encryptor =
        <cbc::Encryptor<aes::Aes128> as KeyIvInit>::new_from_slices(&material[..16], &material[16..32])
            .unwrap();
    let ct_len = {
        encryptor
            .encrypt_padded_mut::<Pkcs7>(&mut buffer, msg_len)
            .unwrap()
            .len()
    };
    buffer.truncate(ct_len);
    let mut out = prefix.to_vec();
    out.extend_from_slice(&sealed_marker);
    out.extend_from_slice(&buffer);
    BASE64.encode(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_key_roundtrips_and_uses_native_cipher_format() {
        let encoded = encode_model_key(" k2a-test-key ");
        assert!(encoded.len() > 30);
        assert_eq!(decode_model_key(&encoded).as_deref(), Some("k2a-test-key"));
        // 随机 nonce：同一密钥两次加密结果不同
        assert_ne!(encode_model_key("k2a-test-key"), encoded);
        // 非本格式（明文 / 乱码）不算匹配
        assert_eq!(decode_model_key("k2a-test-key"), None);
        assert_eq!(decode_model_key(""), None);
    }

    #[test]
    fn auth_envelope_decodes_to_json() {
        let auth = json!({
            "token": "demo-token",
            "userId": "42",
            "userRegion": { "_aiRegion": "normal" }
        });
        // 两个版本前缀都能解
        for variant in [0u8, 1u8] {
            let encoded = encode_auth(&auth, variant);
            let decoded = decode_auth(&encoded).unwrap();
            assert_eq!(decoded["token"], "demo-token");
        }
        assert!(decode_auth("not-base64").is_err());
        assert!(decode_auth(&BASE64.encode([0u8; 60])).is_err());
    }

    #[test]
    fn parse_remote_keeps_only_custom_models_and_selects_ours() {
        let ak = encode_model_key("proxy-key");
        let other = encode_model_key("someone-else");
        let response = json!({
            "code": 0,
            "config_info_list": [{
                "model_detail_list": [
                    {
                        "model_name": "glm-5",
                        "provider": "custom_openai_compatible",
                        "custom_config": {
                            "custom_model_id": 11,
                            "ak": ak,
                            "base_url": "http://127.0.0.1:8787/openai/v1/chat/completions"
                        }
                    },
                    {
                        "model_name": "builtin-x",
                        "provider": "builtin",
                        "custom_config": { "custom_model_id": 0 }
                    },
                    {
                        "model_name": "user-model",
                        "provider": "custom_openai_compatible",
                        "custom_config": { "custom_model_id": "12", "ak": other, "base_url": "http://x" }
                    }
                ]
            }]
        });
        let remote = parse_remote(&response).unwrap();
        assert_eq!(remote.len(), 2);
        let ours = select_ours(&remote, Some("proxy-key"));
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0].model, "glm-5");
        assert_eq!(ours[0].remote_id, 11);
        assert!(select_ours(&remote, None).is_empty());
        assert!(select_ours(&remote, Some("")).is_empty());
    }

    #[test]
    fn add_body_matches_trae_custom_model_shape() {
        let body = add_body("glm-5", "http://127.0.0.1:8787/openai/v1/chat/completions", "enc");
        assert_eq!(body["model_name"], "glm-5");
        assert_eq!(body["provider"], "custom_openai_compatible");
        assert_eq!(body["is_custom"], true);
        assert_eq!(body["ak"], "enc");
        assert_eq!(body["base_url"], "http://127.0.0.1:8787/openai/v1/chat/completions");
        assert!(body["display_name"].as_str().unwrap().chars().count() <= 64);
        assert_eq!(body["config_detail"]["max_turn"], 500);
    }
}
