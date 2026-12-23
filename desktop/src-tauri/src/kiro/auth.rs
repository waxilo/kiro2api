//! Kiro IDE SSO 认证：读取 `~/.aws/sso/cache/kiro-auth-token.json`，
//! 支持 IdC / Social 两种 OIDC token 刷新，并自动发现 Profile ARN。
//! 移植自 kiro2cli/src/auth.js（MIT）。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const TOKEN_REFRESH_SKEW_SECS: i64 = 120;
/// 避免 Windows 网络异常时无超时阻塞导致 UI/IPC 卡死
const KIRO_HTTP_TIMEOUT_SECS: u64 = 30;
/// Kiro 生成/流式请求的总超时：单次 GenerateAssistantResponse（含长思考/大上下文）可能远超 30s，
/// 不能用短超时一刀切，否则会话越用越长后流会被中途切断。
const KIRO_RUNTIME_TIMEOUT_SECS: u64 = 1500;
const PROFILE_ARN_RE: &str = r"^arn:aws[a-z-]*:codewhisperer:[a-z0-9-]+:\d{12}:profile/[A-Za-z0-9_-]+$";

#[derive(Default)]
struct AuthCache {
    cached_profile_arn: Option<String>,
    cached_available_models: Option<Vec<String>>,
    /// modelId → additionalModelRequestFieldsSchema（供 build_kiro_request 做 schema 驱动的字段净化）
    cached_model_schemas: Option<HashMap<String, Value>>,
    /// modelId → 消耗倍率（rateMultiplier，上游计价倍数，如 1.3 = 1.3x credit）
    cached_model_rates: Option<HashMap<String, f64>>,
    /// modelId → 输入模态（上游 `supportedInputTypes` 的小写值，如 ["text","image"]）。
    /// Codex 模型目录的 `input_modalities` 由它生成 —— 写死 ["text"] 会让客户端禁止发图。
    cached_model_input_types: Option<HashMap<String, Vec<String>>>,
}

/// Kiro 账户额度快照（来自 getUsageLimits）。
///
/// 同时用于「返回给前端」与「落盘缓存」两种用途，因此既 `Serialize` 也 `Deserialize`：
/// 缓存要在下一次启动时被读回来，只可写不可读就白存了。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KiroUsageInfo {
    pub subscription_title: Option<String>,
    pub subscription_type: Option<String>,
    pub current_usage: f64,
    pub usage_limit: f64,
    pub remaining: f64,
    pub percent_used: f64,
    pub next_reset_at: Option<String>,
    pub days_until_reset: Option<i64>,
    pub overage_status: Option<String>,
    pub currency: Option<String>,
    pub email: Option<String>,
    /// 数据取得时刻（UTC，RFC3339）。上游响应里没有这个信息，由命令层在查询 / 读缓存时补上。
    pub fetched_at: Option<String>,
}

pub struct Auth {
    pub sso_cache_dir: PathBuf,
    pub profile_arn_override: Option<String>,
    pub management_url: String,
    /// 认证/控制面客户端：短超时（30s），用于 OIDC 刷新、ListAvailableModels、Profile 发现等。
    pub http: Client,
    /// 生成/流式客户端：长超时（1500s），用于 GenerateAssistantResponse 及其流式 body 读取，
    /// 避免单次长生成或大上下文会话被短超时切断。
    pub runtime: Client,
    cache: Mutex<AuthCache>,
}

/// ListAvailableModels 响应 → (去重后的 modelId 列表, schema 表, 倍率表)。
///
/// 倍率取每个模型条目的 `rateMultiplier`（上游计价倍数，1 = 基准，0 = 不计费）；
/// 缺失或不是数字的条目不进表 —— 上层按「未知」处理，界面不显示倍率。
/// `ListAvailableModels` 的解析结果。
///
/// 四份数据出自同一次响应、同一次缓存写入：清单决定界面上有哪些模型，
/// schema 决定请求侧字段净化，倍率决定计价展示，输入模态决定 Codex 目录里
/// 允不允许发图。拆成四个独立请求只会让它们互相漂移。
struct AvailableModels {
    ids: Vec<String>,
    schemas: HashMap<String, Value>,
    rates: HashMap<String, f64>,
    input_types: HashMap<String, Vec<String>>,
}

fn parse_available_models(data: &Value) -> AvailableModels {
    let mut ids: Vec<String> = Vec::new();
    let mut schemas: HashMap<String, Value> = HashMap::new();
    let mut rates: HashMap<String, f64> = HashMap::new();
    let mut input_types: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(models) = data.get("models").and_then(|v| v.as_array()) {
        for model in models {
            let Some(id) = model.get("modelId").and_then(|v| v.as_str()) else {
                continue;
            };
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
            if let Some(schema) = model.get("additionalModelRequestFieldsSchema") {
                schemas.insert(id.to_string(), schema.clone());
            }
            if let Some(rate) = model.get("rateMultiplier").and_then(Value::as_f64) {
                rates.insert(id.to_string(), rate);
            }
            // 上游用大写字面量（TEXT / IMAGE），统一小写：这是 `input_modalities`
            // 在 Codex 目录里的书写形状，也方便下游直接比较。
            if let Some(types) = model.get("supportedInputTypes").and_then(Value::as_array) {
                let mut list: Vec<String> = Vec::new();
                for kind in types.iter().filter_map(Value::as_str) {
                    let kind = kind.to_lowercase();
                    if !list.contains(&kind) {
                        list.push(kind);
                    }
                }
                if !list.is_empty() {
                    input_types.insert(id.to_string(), list);
                }
            }
        }
    }
    AvailableModels {
        ids,
        schemas,
        rates,
        input_types,
    }
}

impl Auth {
    pub fn new(
        sso_cache_dir: PathBuf,
        profile_arn_override: Option<String>,
        _runtime_url: String,
        management_url: String,
    ) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(KIRO_HTTP_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| Client::new());
        let runtime = Client::builder()
            .connect_timeout(Duration::from_secs(KIRO_HTTP_TIMEOUT_SECS))
            .timeout(Duration::from_secs(KIRO_RUNTIME_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            sso_cache_dir,
            profile_arn_override,
            management_url,
            http,
            runtime,
            cache: Mutex::new(AuthCache::default()),
        }
    }

    fn sso_token_path(&self) -> PathBuf {
        self.sso_cache_dir.join("kiro-auth-token.json")
    }

    fn read_sso_token(&self) -> Option<Value> {
        let path = self.sso_token_path();
        if !path.exists() {
            return None;
        }
        fs::read_to_string(&path)
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
    }

    fn read_client_registration(&self, token: &Value) -> Option<Value> {
        let client_id_hash = token.get("clientIdHash").and_then(|v| v.as_str())?;
        let path = self.sso_cache_dir.join(format!("{client_id_hash}.json"));
        if !path.exists() {
            return None;
        }
        fs::read_to_string(&path)
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
    }

    fn write_sso_token_to(&self, path: &PathBuf, clean: &Value) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create SSO cache dir: {e}"))?;
        }
        let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut file = fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to create token temp file: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = file
                .metadata()
                .map(|m| m.permissions())
                .map_err(|e| format!("Failed to stat token file: {e}"))?;
            perms.set_mode(0o600);
            let _ = file.set_permissions(perms);
        }
        writeln!(file, "{}", serde_json::to_string_pretty(clean).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Failed to write token file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("Failed to sync token file: {e}"))?;
        drop(file);
        fs::rename(&tmp_path, path).map_err(|e| format!("Failed to rename token file: {e}"))
    }

    /// 写入耗时进诊断日志：缓存文件被 IDE/CLI 占住时 rename 可能失败甚至卡住，
    /// 是「刷新超时」的候选原因之一 —— 没有耗时数据就无法证实或排除。
    fn write_sso_token(&self, token: &Value, source: &'static str) -> Result<(), String> {
        let started = Instant::now();
        let result = self.write_sso_token_inner(token);
        let suffix = if result.is_ok() { "" } else { "，失败" };
        crate::diag::log(&format!(
            "[refresh:{source}] 写入凭据缓存：{}{suffix}",
            crate::diag::secs(started.elapsed())
        ));
        result
    }

    fn write_sso_token_inner(&self, token: &Value) -> Result<(), String> {
        let mut clean = token.clone();
        if let Some(obj) = clean.as_object_mut() {
            obj.remove("cachePath");
        }
        // 始终写入规范路径，保证 get_sso_token_expiry / kiro_status 读到最新 expiresAt
        let canonical = self.sso_token_path();
        self.write_sso_token_to(&canonical, &clean)?;
        // 若 token 自带 cachePath 且与规范路径不同，同步一份给 IDE/CLI
        if let Some(extra) = token
            .get("cachePath")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
        {
            if extra != canonical {
                let _ = self.write_sso_token_to(&extra, &clean);
            }
        }
        Ok(())
    }

    fn is_fresh_expires_at(expires_at: Option<&str>) -> bool {
        let Some(expires_at) = expires_at else {
            return false;
        };
        let Some(expires_ms) = parse_expiry_ms(expires_at) else {
            return false;
        };
        expires_ms > now_ms() + TOKEN_REFRESH_SKEW_SECS * 1000
    }

    fn token_response_to_cache(&self, token: &Value, response: &Value) -> Result<Value, String> {
        let access_token = response
            .get("accessToken")
            .or_else(|| response.get("access_token"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Token refresh response did not include accessToken.".to_string())?;
        let refresh_token = response
            .get("refreshToken")
            .or_else(|| response.get("refresh_token"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| token.get("refreshToken").and_then(|v| v.as_str()).map(|s| s.to_string()));
        let expires_in = response
            .get("expiresIn")
            .or_else(|| response.get("expires_in"))
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);

        let mut result = token.clone();
        if let Some(obj) = result.as_object_mut() {
            obj.insert("accessToken".to_string(), Value::String(access_token.to_string()));
            if let Some(refresh_token) = refresh_token {
                obj.insert("refreshToken".to_string(), Value::String(refresh_token));
            }
            let expires_at = (Utc::now() + chrono::Duration::seconds(expires_in))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            obj.insert("expiresAt".to_string(), Value::String(expires_at));
        }
        Ok(result)
    }

    fn refresh_idc(&self, token: &Value, source: &'static str) -> Result<Value, String> {
        let client_registration = self.read_client_registration(token);
        let (client_id, client_secret) = match client_registration.as_ref() {
            Some(registration) => (
                registration.get("clientId").and_then(|v| v.as_str()),
                registration.get("clientSecret").and_then(|v| v.as_str()),
            ),
            None => (None, None),
        };
        let (Some(client_id), Some(client_secret)) = (client_id, client_secret) else {
            return Err("SSO access token expired, but no valid client registration was found.".to_string());
        };
        if !Self::is_fresh_expires_at(
            client_registration.as_ref().and_then(|r| r.get("expiresAt")).and_then(|v| v.as_str()),
        ) {
            return Err("SSO client registration expired. Reopen Kiro and sign in again.".to_string());
        }

        let region = token.get("region").and_then(|v| v.as_str()).unwrap_or("us-east-1");
        let url = format!("https://oidc.{region}.amazonaws.com/token");
        // 请求耗时单独成行：国内网络下这条请求顶满 30s 超时是「刷新超时」最常见的原因，
        // 状态码 / 错误文本配合耗时就能把「上游慢」和「回话丢」区分开。
        let started = Instant::now();
        let response = self
            .http
            .post(url.as_str())
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("user-agent", "KiroIDE")
            .json(&json!({
                "clientId": client_id,
                "clientSecret": client_secret,
                "grantType": "refresh_token",
                "refreshToken": token.get("refreshToken").and_then(|v| v.as_str()).unwrap_or(""),
            }))
            .send();
        let elapsed = crate::diag::secs(started.elapsed());
        crate::diag::log(&match &response {
            Ok(r) => format!("[refresh:{source}] 上游请求 {url}：{elapsed}，HTTP {}", r.status()),
            Err(e) => format!(
                "[refresh:{source}] 上游请求 {url}：{elapsed}，失败：{}",
                super::net::describe_reqwest_error(e)
            ),
        });
        let response = response.map_err(|e| super::net::describe_reqwest_error(&e))?;

        let status = response.status();
        let text = response.text().unwrap_or_default();
        let data: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| json!({ "message": text }))
        };

        if !status.is_success() {
            let message = data
                .get("error_description")
                .or_else(|| data.get("message"))
                .or_else(|| data.get("error"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("SSO OIDC refresh failed: {status}"));
            return Err(message);
        }

        let mut refreshed = self.token_response_to_cache(token, &data)?;
        if let Some(obj) = refreshed.as_object_mut() {
            obj.insert("authMethod".to_string(), Value::String("IdC".to_string()));
            obj.insert("provider".to_string(), token.get("provider").cloned().unwrap_or(Value::Null));
            obj.insert("region".to_string(), Value::String(region.to_string()));
        }
        self.write_sso_token(&refreshed, source)?;
        Ok(refreshed)
    }

    fn refresh_social(&self, token: &Value, source: &'static str) -> Result<Value, String> {
        let url = "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken";
        let started = Instant::now();
        let response = self
            .http
            .post(url)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("user-agent", "KiroIDE")
            .json(&json!({
                "refreshToken": token.get("refreshToken").and_then(|v| v.as_str()).unwrap_or(""),
            }))
            .send();
        let elapsed = crate::diag::secs(started.elapsed());
        crate::diag::log(&match &response {
            Ok(r) => format!("[refresh:{source}] 上游请求 {url}：{elapsed}，HTTP {}", r.status()),
            Err(e) => format!(
                "[refresh:{source}] 上游请求 {url}：{elapsed}，失败：{}",
                super::net::describe_reqwest_error(e)
            ),
        });
        let response = response.map_err(|e| super::net::describe_reqwest_error(&e))?;

        let status = response.status();
        let text = response.text().unwrap_or_default();
        let data: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| json!({ "message": text }))
        };

        if !status.is_success() {
            let message = data
                .get("message")
                .or_else(|| data.get("error_description"))
                .or_else(|| data.get("error"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Kiro auth refresh failed: {status}"));
            return Err(message);
        }

        let mut refreshed = self.token_response_to_cache(token, &data)?;
        if let Some(obj) = refreshed.as_object_mut() {
            obj.insert(
                "authMethod".to_string(),
                Value::String(
                    token.get("authMethod").and_then(|v| v.as_str()).unwrap_or("social").to_string(),
                ),
            );
            obj.insert("provider".to_string(), token.get("provider").cloned().unwrap_or(Value::Null));
            if let Some(profile_arn) = data
                .get("profileArn")
                .and_then(|v| v.as_str())
                .or_else(|| token.get("profileArn").and_then(|v| v.as_str()))
            {
                obj.insert("profileArn".to_string(), Value::String(profile_arn.to_string()));
            }
        }
        self.write_sso_token(&refreshed, source)?;
        Ok(refreshed)
    }

    fn refresh_sso_token(&self, token: &Value, source: &'static str) -> Result<Value, String> {
        if token.get("refreshToken").and_then(|v| v.as_str()).is_none() {
            return Err("SSO access token expired, and no refreshToken was found.".to_string());
        }
        let refreshed = match token.get("authMethod").and_then(|v| v.as_str()) {
            Some("IdC") => self.refresh_idc(token, source)?,
            Some("social") => self.refresh_social(token, source)?,
            other => {
                return Err(format!(
                    "Unsupported authMethod for refresh: {}",
                    other.unwrap_or("unknown")
                ))
            }
        };
        if self.cloud_managed() {
            // 主设备续签完：后台把新令牌上传回云池，从设备下一轮 ping 就能拿到
            crate::pool::publish_cloud_refresh(self.sso_cache_dir.clone());
        }
        Ok(refreshed)
    }

    /// 这个凭据目录是否归云池托管（`数据目录/accounts/cloud/*`）。
    fn cloud_managed(&self) -> bool {
        self.sso_cache_dir
            .starts_with(crate::paths::accounts_root().join("cloud"))
    }

    /// 云池账号在这台机器上是否禁止本地续签。
    ///
    /// 池里的账号只由**该池的主设备**续签（续签后上传云端）；从设备池的账号（以及未绑定 /
    /// 遗留目录）不碰 refreshToken，只从 ping 的 pong 取最新令牌 —— 否则多台机器各刷一次会
    /// 把单链轮换的 refreshToken 顶死。角色按账号所属池判断：同一台机器可以是池 A 主设备、
    /// 池 B 从设备。
    fn cloud_renewal_locked(&self) -> bool {
        self.cloud_managed() && !crate::pool::dir_is_master(&self.sso_cache_dir)
    }

    fn get_fresh_sso_token(&self) -> Result<Option<Value>, String> {
        let token = self.read_sso_token();
        let Some(token) = token else {
            return Ok(None);
        };
        if token.get("accessToken").and_then(|v| v.as_str()).is_none()
            && token.get("refreshToken").and_then(|v| v.as_str()).is_none()
        {
            return Ok(None);
        }
        if token.get("accessToken").and_then(|v| v.as_str()).is_some()
            && Self::is_fresh_expires_at(token.get("expiresAt").and_then(|v| v.as_str()))
        {
            return Ok(Some(token));
        }
        if self.cloud_renewal_locked() {
            // 从设备过期也不在这里刷：原样交出去，等主设备续签上传后本机 ping 取最新令牌
            return Ok(Some(token));
        }
        let refreshed = self.refresh_sso_token(&token, "到期自动")?;
        Ok(Some(refreshed))
    }

    /// 是否配置了环境变量凭据（`KIRO_AUTHORIZATION` / `KIRO_ACCESS_TOKEN`）。
    /// 环境变量凭据优先于所有磁盘账号，调度器据此决定不按账号路由。
    pub(crate) fn env_authorization_available() -> bool {
        Self::get_env_authorization().is_some()
    }

    fn get_env_authorization() -> Option<String> {
        if let Ok(value) = std::env::var("KIRO_AUTHORIZATION") {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
        if let Ok(value) = std::env::var("KIRO_ACCESS_TOKEN") {
            if !value.trim().is_empty() {
                let trimmed = value.trim();
                return Some(if trimmed.starts_with("Bearer ") {
                    trimmed.to_string()
                } else {
                    format!("Bearer {trimmed}")
                });
            }
        }
        None
    }

    fn is_valid_profile_arn(arn: &str) -> bool {
        regex::Regex::new(PROFILE_ARN_RE)
            .map(|re| re.is_match(arn))
            .unwrap_or(false)
    }

    fn get_profile_arn_region(arn: &str) -> Option<String> {
        if !Self::is_valid_profile_arn(arn) {
            return None;
        }
        arn.split(':').nth(3).map(|s| s.to_string())
    }

    pub fn get_sso_profile_arn(&self) -> Option<String> {
        if let Some(cached) = self.cache.lock().ok().and_then(|c| c.cached_profile_arn.clone()) {
            return Some(cached);
        }
        let token = self.read_sso_token();
        let arn = token
            .and_then(|t| t.get("profileArn").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .or_else(|| self.profile_arn_override.clone());
        arn.filter(|arn| Self::is_valid_profile_arn(arn))
    }

    /// 自动发现 Profile ARN（多种 Kiro/CodeWhisperer 端点形状依次尝试）。
    pub fn discover_profile_arn(&self) -> Result<Option<String>, String> {
        if let Some(cached) = self.cache.lock().ok().and_then(|c| c.cached_profile_arn.clone()) {
            return Ok(Some(cached));
        }
        let token = self.read_sso_token();
        if let Some(arn) = token
            .as_ref()
            .and_then(|t| t.get("profileArn").and_then(|v| v.as_str()))
            .filter(|arn| Self::is_valid_profile_arn(arn))
        {
            if let Ok(mut cache) = self.cache.lock() {
                cache.cached_profile_arn = Some(arn.to_string());
            }
            return Ok(Some(arn.to_string()));
        }
        if let Some(arn) = self
            .profile_arn_override
            .as_deref()
            .filter(|arn| Self::is_valid_profile_arn(arn))
        {
            if let Ok(mut cache) = self.cache.lock() {
                cache.cached_profile_arn = Some(arn.to_string());
            }
            return Ok(Some(arn.to_string()));
        }

        let Some(auth_header) = self.get_authorization()? else {
            return Ok(None);
        };
        let region = token
            .as_ref()
            .and_then(|t| t.get("region").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
            .or_else(|| {
                self.profile_arn_override
                    .as_deref()
                    .and_then(Self::get_profile_arn_region)
            })
            .unwrap_or_else(|| "us-east-1".to_string());

        let management_url = self.management_url.trim_end_matches('/');
        let attempts: Vec<(String, &str, Option<Value>)> = vec![
            (
                format!("{management_url}/ListAvailableProfiles"),
                "POST",
                Some(json!({})),
            ),
            (format!("{management_url}/ListAvailableProfiles"), "GET", None),
            (
                format!("https://codewhisperer.{region}.amazonaws.com/ListAvailableProfiles"),
                "POST",
                Some(json!({})),
            ),
            (
                format!("https://codewhisperer.{region}.amazonaws.com/ListAvailableProfiles"),
                "GET",
                None,
            ),
        ];

        for (url, method, body) in attempts {
            let mut request = self
                .http
                .request(reqwest::Method::from_bytes(method.as_bytes()).unwrap(), &url)
                .header("authorization", &auth_header)
                .header("tokentype", "SSO_OIDC")
                .header("user-agent", "KiroIDE");
            if method == "POST" {
                request = request.header("content-type", "application/json");
                if let Some(body) = &body {
                    request = request.json(body);
                }
            }
            match request.send() {
                Ok(response) => {
                    let status = response.status();
                    self.report_upstream_auth_failure(status);
                    let text = response.text().unwrap_or_default();
                    if !status.is_success() {
                        continue;
                    }
                    let data: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
                    let profiles = data
                        .get("profiles")
                        .or_else(|| data.get("profileSummaries"))
                        .or_else(|| data.get("availableProfiles"))
                        .or_else(|| data.get("items"))
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let arns: Vec<String> = profiles
                        .iter()
                        .filter_map(|p| p.get("arn").and_then(|v| v.as_str()))
                        .filter(|arn| Self::is_valid_profile_arn(arn))
                        .map(|s| s.to_string())
                        .collect();
                    let arn = arns
                        .iter()
                        .find(|arn| Self::get_profile_arn_region(arn).as_deref() == Some(region.as_str()))
                        .or_else(|| arns.first())
                        .cloned()
                        .or_else(|| {
                            data.get("profileArn")
                                .and_then(|v| v.as_str())
                                .filter(|arn| Self::is_valid_profile_arn(arn))
                                .map(|s| s.to_string())
                        });
                    if let Some(arn) = arn {
                        if let Ok(mut cache) = self.cache.lock() {
                            cache.cached_profile_arn = Some(arn.clone());
                        }
                        return Ok(Some(arn));
                    }
                }
                Err(_) => continue,
            }
        }
        Ok(None)
    }

    /// 获取 `Bearer <access_token>`，必要时自动刷新。
    pub fn get_authorization(&self) -> Result<Option<String>, String> {
        if let Some(env_auth) = Self::get_env_authorization() {
            return Ok(Some(env_auth));
        }
        let sso_token = self.read_sso_token();
        if sso_token.is_some() {
            if let Some(fresh) = self.get_fresh_sso_token()? {
                if let Some(access_token) = fresh.get("accessToken").and_then(|v| v.as_str()) {
                    return Ok(Some(format!("Bearer {access_token}")));
                }
            }
        }
        Ok(None)
    }

    /// 向上游发请求收到 401 时调用：若本目录归云池托管，把当前 accessToken 上报云池
    /// 标记为不可用（服务端只存哈希；非云池账号 / 非 401 直接忽略）。
    pub fn report_upstream_auth_failure(&self, status: reqwest::StatusCode) {
        if status != reqwest::StatusCode::UNAUTHORIZED || !self.cloud_managed() {
            return;
        }
        let Some(token) = self
            .read_sso_token()
            .and_then(|token| token.get("accessToken").and_then(Value::as_str).map(str::to_string))
        else {
            return;
        };
        crate::pool::report_invalid_token(self.sso_cache_dir.clone(), token);
    }

    /// 认证失败后强制刷新一次 token，返回是否刷新成功。
    pub fn refresh_after_auth_failure(&self) -> Result<bool, String> {
        if Self::get_env_authorization().is_some() {
            return Ok(false);
        }
        // 从设备上的云池账号不由本机续签（主设备统一续签并上传，见 cloud_renewal_locked）
        if self.cloud_renewal_locked() {
            return Ok(false);
        }
        if let Some(token) = self.read_sso_token() {
            if token.get("refreshToken").and_then(|v| v.as_str()).is_some() {
                self.refresh_sso_token(&token, "请求重试")?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 强制刷新 SSO。成功时返回 `(true, 新的 expiresAt)`，便于调用方直接回传 UI。
    ///
    /// 云池托管目录在从设备上直接返回 `false`（不刷）：续签由主设备负责，从设备只从云端取。
    /// 主设备则会走正常刷新，成功后 `refresh_sso_token` 会触发上传回云池。
    pub fn force_refresh(&self, source: &'static str) -> Result<(bool, Option<String>), String> {
        if self.cloud_renewal_locked() {
            return Ok((false, self.get_sso_token_expiry()));
        }
        if let Some(token) = self.read_sso_token() {
            if token.get("refreshToken").and_then(|v| v.as_str()).is_some() {
                let refreshed = self.refresh_sso_token(&token, source)?;
                let expires = refreshed
                    .get("expiresAt")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                return Ok((true, expires));
            }
        }
        Ok((false, self.get_sso_token_expiry()))
    }

    /// 这个 Auth 指向的凭据目录里有什么（只描述，不做判断）。
    ///
    /// 账号来源（登录 / kiro-cli / 桌面端）由 `crate::accounts` 说，这一层看不到
    /// 「目录属于谁」；它只负责两件本层才知道的事：环境变量鉴权、以及目录里那份令牌。
    pub fn describe_auth_source(&self) -> String {
        if Self::get_env_authorization().is_some() {
            return "环境变量 KIRO_AUTHORIZATION/KIRO_ACCESS_TOKEN".to_string();
        }
        if let Some(token) = self.read_sso_token() {
            if token.get("accessToken").and_then(|v| v.as_str()).is_some()
                || token.get("refreshToken").and_then(|v| v.as_str()).is_some()
            {
                let expires = token
                    .get("expiresAt")
                    .and_then(|v| v.as_str())
                    .map(|s| format!("，过期 {s}"))
                    .unwrap_or_default();
                return format!("{} {expires}", self.sso_token_path().display());
            }
        }
        "未找到 Kiro 凭据".to_string()
    }

    pub fn get_sso_token_expiry(&self) -> Option<String> {
        self.read_sso_token()
            .and_then(|t| t.get("expiresAt").and_then(|v| v.as_str()).map(|s| s.to_string()))
    }

    /// 拉取当前账户可用模型列表（Kiro 模型 ID），带缓存。
    /// 账户套餐可能不含 Claude 模型（如仅有 GPT/DeepSeek/GLM 等），
    /// 代理据此做默认模型与降级选择，避免向 Kiro 请求不可用模型。
    ///
    /// 管理面网络/上游失败时回退到上次成功缓存：请求热路径在弱网下不会
    /// 每次都等满 30s 短超时，而是用已缓存的模型列表继续服务。
    pub fn list_available_models(&self) -> Result<Vec<String>, String> {
        if let Some(cached) = self.cache.lock().ok().and_then(|c| c.cached_available_models.clone()) {
            return Ok(cached);
        }
        match self.fetch_available_models() {
            Ok(ids) => {
                if !ids.is_empty() {
                    if let Ok(mut cache) = self.cache.lock() {
                        cache.cached_available_models = Some(ids.clone());
                    }
                }
                Ok(ids)
            }
            Err(e) => {
                if let Some(cached) = self.cache.lock().ok().and_then(|c| c.cached_available_models.clone()) {
                    return Ok(cached);
                }
                Err(e)
            }
        }
    }

    /// 实际打 `ListAvailableModels` 的拉取逻辑（不含缓存兜底），供 list_available_models 调用。
    fn fetch_available_models(&self) -> Result<Vec<String>, String> {
        let profile_arn = match self.get_sso_profile_arn() {
            Some(arn) => arn,
            None => match self.discover_profile_arn()? {
                Some(arn) => arn,
                None => return Ok(Vec::new()),
            },
        };
        let Some(auth_header) = self.get_authorization()? else {
            return Ok(Vec::new());
        };
        let management_url = self.management_url.trim_end_matches('/');
        let response = self
            .http
            .post(format!("{management_url}/ListAvailableModels"))
            .header("authorization", &auth_header)
            .header("tokentype", "SSO_OIDC")
            .header("content-type", "application/x-amz-json-1.0")
            .header("x-amz-target", "KiroControlPlaneBearerService.ListAvailableModels")
            .header("user-agent", "KiroIDE")
            .json(&json!({ "origin": "AI_EDITOR", "profileArn": profile_arn }))
            .send()
            .map_err(|e| super::net::describe_reqwest_error(&e))?;
        let status = response.status();
        self.report_upstream_auth_failure(status);
        let data: Value = response.json().unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            return Err(format!("ListAvailableModels failed: {status}"));
        }
        let parsed = parse_available_models(&data);
        if !parsed.ids.is_empty() {
            if let Ok(mut cache) = self.cache.lock() {
                cache.cached_model_schemas = Some(parsed.schemas);
                cache.cached_model_rates = Some(parsed.rates);
                cache.cached_model_input_types = Some(parsed.input_types);
            }
        }
        Ok(parsed.ids)
    }

    /// modelId → 消耗倍率（rateMultiplier）整表。未枚举过模型时先触发一次
    /// ListAvailableModels 缓存；从没拿到过倍率（旧缓存/上游没给）时返回空表。
    pub fn model_rates(&self) -> HashMap<String, f64> {
        if self
            .cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_rates.clone())
            .is_none()
        {
            let _ = self.list_available_models();
        }
        self.cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_rates.clone())
            .unwrap_or_default()
    }

    /// modelId → 输入模态（上游 `supportedInputTypes` 的小写值，如 `["text","image"]`）。
    ///
    /// 未枚举过模型时先触发一次 ListAvailableModels 缓存；旧缓存里没有这个字段时返回空表
    /// —— 调用方按模型家族兜底（见 [`crate::kiro::models::default_input_modalities`]）。
    pub fn model_input_types(&self) -> HashMap<String, Vec<String>> {
        if self
            .cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_input_types.clone())
            .is_none()
        {
            let _ = self.list_available_models();
        }
        self.cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_input_types.clone())
            .unwrap_or_default()
    }

    /// 取指定模型（Kiro 内部 modelId）的 additionalModelRequestFieldsSchema。
    /// 若尚未枚举模型，先触发一次 ListAvailableModels 缓存。用于请求侧 schema 驱动的字段净化。
    pub fn model_schema(&self, model_id: &str) -> Option<Value> {
        if self
            .cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_schemas.clone())
            .is_none()
        {
            let _ = self.list_available_models();
        }
        self.cache
            .lock()
            .ok()
            .and_then(|c| c.cached_model_schemas.clone())
            .and_then(|map| map.get(model_id).cloned())
    }

    /// 从可用模型里挑一个稳妥默认：优先 Claude 系（最贴近 Anthropic 语义），
    /// 否则退回第一个可用模型。失败或为空时返回 None，由调用方回退到内置默认。
    pub fn pick_available_default_model(&self) -> Option<String> {
        let models = self.list_available_models().ok()?;
        pick_default_model(&models)
    }

    /// 查询当前账户 Kiro Credits 额度（不消耗额度）。
    ///
    /// `GET https://q.{region}.amazonaws.com/getUsageLimits?...`
    pub fn get_usage_limits(&self) -> Result<KiroUsageInfo, String> {
        let Some(auth_header) = self.get_authorization()? else {
            return Err("未找到 Kiro 凭据，请先登录 Kiro IDE".to_string());
        };
        let profile_arn = match self.get_sso_profile_arn() {
            Some(arn) => arn,
            None => match self.discover_profile_arn()? {
                Some(arn) => arn,
                None => return Err("未找到 Profile ARN，无法查询额度".to_string()),
            },
        };
        let region = Self::get_profile_arn_region(&profile_arn)
            .or_else(|| {
                self.read_sso_token()
                    .and_then(|t| t.get("region").and_then(|v| v.as_str()).map(|s| s.to_string()))
            })
            .unwrap_or_else(|| "us-east-1".to_string());

        let mut url = reqwest::Url::parse(&format!(
            "https://q.{region}.amazonaws.com/getUsageLimits"
        ))
        .map_err(|e| format!("构造额度查询 URL 失败: {e}"))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("isEmailRequired", "true");
            pairs.append_pair("origin", "AI_EDITOR");
            pairs.append_pair("resourceType", "AGENTIC_REQUEST");
            pairs.append_pair("profileArn", &profile_arn);
        }

        let mut request = self
            .http
            .get(url)
            .header("authorization", &auth_header)
            .header("accept", "application/json")
            .header("user-agent", "KiroIDE");

        // Social / 外部 IdP 账户需要 TokenType，否则部分区域会 403
        if let Some(token) = self.read_sso_token() {
            let auth_method = token
                .get("authMethod")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if auth_method == "social" || auth_method.contains("external") {
                request = request.header("TokenType", "EXTERNAL_IDP");
            }
        }

        let response = request
            .send()
            .map_err(|e| super::net::describe_reqwest_error(&e))?;
        let status = response.status();
        self.report_upstream_auth_failure(status);
        let data: Value = response.json().unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            let reason = data
                .get("reason")
                .and_then(|v| v.as_str())
                .or_else(|| data.get("message").and_then(|v| v.as_str()))
                .unwrap_or("");
            return Err(if reason.is_empty() {
                format!("查询 Kiro 额度失败: HTTP {status}")
            } else {
                format!("查询 Kiro 额度失败: HTTP {status} ({reason})")
            });
        }

        Ok(parse_kiro_usage_limits(&data))
    }
}

/// 从一份模型清单里挑默认模型：Claude 系 → 含 opus → 含 sonnet → 第一个。
///
/// 独立成自由函数，是因为挑选逻辑有两类调用方：一类手里已经有清单
/// （持久化缓存，零网络），一类需要先问上游（[`Auth::pick_available_default_model`]）。
/// 挑选规则只有一份，两边才不会挑出不一样的结果。
pub fn pick_default_model(models: &[String]) -> Option<String> {
    if models.is_empty() {
        return None;
    }
    let claude = models
        .iter()
        .find(|m| m.starts_with("claude-"))
        .cloned()
        .or_else(|| models.iter().find(|m| m.to_lowercase().contains("opus")).cloned())
        .or_else(|| models.iter().find(|m| m.to_lowercase().contains("sonnet")).cloned());
    Some(claude.unwrap_or_else(|| models[0].clone()))
}

fn json_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|n| n as f64))
        .or_else(|| value.as_u64().map(|n| n as f64))
        .or_else(|| value.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn format_epoch_reset(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        if !s.trim().is_empty() {
            return Some(s.to_string());
        }
    }
    let ts = json_f64(value)?;
    // 上游可能返回秒或毫秒 epoch（含科学计数法 float）
    let secs = if ts > 10_000_000_000.0 {
        (ts / 1000.0) as i64
    } else {
        ts as i64
    };
    // 过滤 day-of-month 等非 epoch 小数（如 1），避免解析成 1970
    if secs < 1_600_000_000 {
        return None;
    }
    DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339())
}

/// 由重置时间推算剩余整天数（向上取整；已过期为 0）。
fn days_until_reset_from_at(reset_at: &str) -> Option<i64> {
    let reset_ms = parse_expiry_ms(reset_at)?;
    let remaining_ms = reset_ms - now_ms();
    if remaining_ms <= 0 {
        return Some(0);
    }
    Some((remaining_ms + 86_400_000 - 1) / 86_400_000)
}

fn parse_kiro_usage_limits(data: &Value) -> KiroUsageInfo {
    let subscription = data.get("subscriptionInfo").cloned().unwrap_or(Value::Null);
    let overage = data
        .get("overageConfiguration")
        .cloned()
        .unwrap_or(Value::Null);
    let user = data.get("userInfo").cloned().unwrap_or(Value::Null);

    let breakdowns = data
        .get("usageBreakdownList")
        .or_else(|| data.get("usageBreakdowns"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let credit = breakdowns
        .iter()
        .find(|item| {
            item.get("resourceType")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .eq_ignore_ascii_case("CREDIT")
                || item
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .eq_ignore_ascii_case("CREDIT")
        })
        .or_else(|| breakdowns.first())
        .cloned()
        .unwrap_or(Value::Null);

    let current_usage = credit
        .get("currentUsageWithPrecision")
        .and_then(json_f64)
        .or_else(|| credit.get("currentUsage").and_then(json_f64))
        .unwrap_or(0.0);
    let usage_limit = credit
        .get("usageLimitWithPrecision")
        .and_then(json_f64)
        .or_else(|| credit.get("usageLimit").and_then(json_f64))
        .unwrap_or(0.0);
    let remaining = (usage_limit - current_usage).max(0.0);
    let percent_used = if usage_limit > 0.0 {
        (current_usage / usage_limit * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    let next_reset_at = data
        .get("nextDateReset")
        .and_then(format_epoch_reset)
        .or_else(|| credit.get("nextDateReset").and_then(format_epoch_reset))
        .or_else(|| credit.get("resetDate").and_then(|v| v.as_str().map(|s| s.to_string())));

    // 上游经常返回 daysUntilReset=0，真实周期在 nextDateReset；优先按重置时间推算。
    let upstream_days = data
        .get("daysUntilReset")
        .and_then(|v| v.as_i64().or_else(|| json_f64(v).map(|n| n as i64)));
    let computed_days = next_reset_at
        .as_deref()
        .and_then(days_until_reset_from_at);
    let days_until_reset = match (upstream_days, computed_days) {
        (_, Some(computed)) if computed > 0 => Some(computed),
        (Some(upstream), Some(computed)) if upstream > 0 => Some(upstream.max(computed)),
        (Some(upstream), None) if upstream > 0 => Some(upstream),
        (_, Some(computed)) => Some(computed),
        (Some(upstream), None) => Some(upstream),
        _ => None,
    };

    KiroUsageInfo {
        subscription_title: subscription
            .get("subscriptionTitle")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        subscription_type: subscription
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        current_usage,
        usage_limit,
        remaining,
        percent_used,
        next_reset_at,
        days_until_reset,
        overage_status: overage
            .get("overageStatus")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        currency: credit
            .get("currency")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        email: user
            .get("email")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        fetched_at: None,
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// 解析过期时间：优先 RFC3339，其次 epoch 毫秒/秒。
/// `pub(crate)`：凭据桥接要判断现有令牌还能不能用，避免两个地方各写一份解析。
pub(crate) fn parse_expiry_ms(value: &str) -> Option<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(ms) = value.trim().parse::<f64>() {
        if ms > 1e12 {
            return Some(ms as i64);
        }
        return Some((ms * 1000.0) as i64);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_available_models_extracts_ids_schemas_and_rates() {
        let data = json!({
            "models": [
                {
                    "modelId": "claude-sonnet-5",
                    "additionalModelRequestFieldsSchema": { "properties": {} },
                    "rateMultiplier": 1,
                    "rateUnit": "Credit",
                    "tokenLimits": { "maxInputTokens": 200_000, "maxOutputTokens": 64_000 }
                },
                { "modelId": "gpt-5.6-terra", "rateMultiplier": 1.3, "supportedInputTypes": ["TEXT", "IMAGE"] },
                // 没给倍率 / 倍率不是数字：不进倍率表，但不影响 id 与 schema
                { "modelId": "deepseek-v3", "rateMultiplier": "free", "supportedInputTypes": ["TEXT"] },
                { "modelId": "mystery-model" }
            ]
        });
        let parsed = parse_available_models(&data);
        assert_eq!(parsed.ids, vec!["claude-sonnet-5", "gpt-5.6-terra", "deepseek-v3", "mystery-model"]);
        assert_eq!(parsed.schemas.len(), 1);
        assert!(parsed.schemas.contains_key("claude-sonnet-5"));
        assert_eq!(parsed.rates.get("claude-sonnet-5"), Some(&1.0));
        assert_eq!(parsed.rates.get("gpt-5.6-terra"), Some(&1.3));
        assert!(!parsed.rates.contains_key("deepseek-v3"));
        assert!(!parsed.rates.contains_key("mystery-model"));
        // 模态一律小写：这是 Codex 目录 input_modalities 的书写形状
        assert_eq!(
            parsed.input_types.get("gpt-5.6-terra"),
            Some(&vec!["text".to_string(), "image".to_string()])
        );
        assert_eq!(parsed.input_types.get("deepseek-v3"), Some(&vec!["text".to_string()]));
        // 上游没给 supportedInputTypes 时不编造：由调用方按家族兜底
        assert!(!parsed.input_types.contains_key("mystery-model"));
    }

    #[test]
    fn parse_available_models_tolerates_junk_and_dedups_ids() {
        let parsed = parse_available_models(&json!({}));
        assert!(parsed.ids.is_empty() && parsed.schemas.is_empty() && parsed.rates.is_empty());
        assert!(parsed.input_types.is_empty());
        let parsed = parse_available_models(&json!({
            "models": [
                { "modelId": "gpt-5", "rateMultiplier": 0, "supportedInputTypes": ["TEXT", "IMAGE", "image"] },
                { "modelId": "gpt-5", "rateMultiplier": 9 }
            ]
        }));
        // 重复 id 只留首见；倍率随最后一个同名条目覆盖（与 schema 表同口径）
        assert_eq!(parsed.ids, vec!["gpt-5"]);
        assert_eq!(parsed.rates.get("gpt-5"), Some(&9.0));
        // 同一条目里重复的模态去重保序
        assert_eq!(
            parsed.input_types.get("gpt-5"),
            Some(&vec!["text".to_string(), "image".to_string()])
        );
    }

    #[test]
    fn default_model_pick_prefers_claude_and_survives_empty_list() {
        let pick = |models: &[&str]| -> Option<String> {
            pick_default_model(&models.iter().map(|m| m.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(pick(&["gpt-5", "claude-opus-5"]), Some("claude-opus-5".to_string()));
        // 部分套餐不含 Claude：退而求其次按 opus / sonnet / 首个的顺序兜
        assert_eq!(pick(&["gpt-5", "x-opus-x"]), Some("x-opus-x".to_string()));
        assert_eq!(pick(&["gpt-5", "x-sonnet-x"]), Some("x-sonnet-x".to_string()));
        assert_eq!(pick(&["gpt-5"]), Some("gpt-5".to_string()));
        // 空清单必须返回 None：调用方据此回退内置默认，而不是挑出一个空串
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn usage_prefers_next_date_when_days_is_zero() {
        // 约 20 天后
        let reset_secs = Utc::now().timestamp() + 20 * 86_400;
        let data = json!({
            "daysUntilReset": 0,
            "nextDateReset": reset_secs as f64,
            "subscriptionInfo": { "subscriptionTitle": "KIRO PRO", "type": "Q_DEVELOPER_STANDALONE_PRO" },
            "usageBreakdownList": [{
                "resourceType": "CREDIT",
                "currentUsage": 10,
                "usageLimit": 1000
            }]
        });
        let info = parse_kiro_usage_limits(&data);
        assert!(info.days_until_reset.unwrap_or(0) >= 19);
        assert!(info.days_until_reset.unwrap_or(0) <= 21);
        assert!(info.next_reset_at.is_some());
    }

    #[test]
    fn usage_ignores_day_of_month_as_epoch() {
        let data = json!({
            "daysUntilReset": 0,
            "nextDateReset": 1,
            "usageBreakdownList": [{ "resourceType": "CREDIT", "currentUsage": 1, "usageLimit": 50 }]
        });
        let info = parse_kiro_usage_limits(&data);
        assert!(info.next_reset_at.is_none());
    }
}
