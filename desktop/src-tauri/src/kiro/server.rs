//! 本地 HTTP 代理：把 Anthropic Messages API 请求转发到 Kiro 后端。
//! 移植自 kiro2cli/src/server.js + proxy-kiro.js（MIT）。
//!
//! 端点：
//! - GET  /health, /          → 健康检查
//! - GET  /v1/models          → Kiro 模型列表（Anthropic 形状，供 Claude Code / ccm 模型选择器）
//! - POST /v1/messages/count_tokens → token 估算
//! - POST /v1/messages        → 对话（SSE 流式 / 非流式）
//!
//! Anthropic 兼容入口（前缀 /anthropic，与 /openai 对称）：界面给出的接入地址是
//! `{origin}/anthropic`，客户端在它后面自己拼 `/v1/messages` 等标准路径。
//! 根路径下的同款路由**保留**：已经按旧地址（裸 origin）配置好的客户端不受升级影响。
//!
//! OpenAI 兼容入口（同一监听端口，按路径分流；前缀 /openai/v1）：
//! - GET  /openai/v1/models              → 模型列表（OpenAI 形状）
//! - POST /openai/v1/chat/completions    → 对话（OpenAI 形状，SSE 流式 / 非流式）
//! - POST /openai/v1/responses           → 对话（Responses API 形状，Codex CLI 用；
//!                                          见 `crate::kiro::responses`）
//!
//! 两套入口共用同一中间层（Host/Origin 校验、密钥鉴权、并发许可、同请求去重、
//! 健康自愈）与同一上游转换，差异只体现在入参归一化与出参构造（见 `crate::kiro::openai`）。
//! 注意 `GET /v1/models` 保持 Anthropic 形状不变 —— Claude Code 与前端模型选择器都依赖
//! 它的 `data[].id` 与 `has_more`/`first_id` 字段，OpenAI 形状另行开路径，避免破坏既有契约。

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, Response as ReqwestResponse};
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use uuid::Uuid;

use crate::kiro::auth::Auth;
use crate::routing::{self, AccountRouter, RoutedAccount};
use crate::kiro::eventstream::{
    collect_kiro_text, extract_reasoning_parts, parse_event_stream_checked, IncrementalEventStream,
    KiroEvent,
};
use crate::kiro::media::{normalize_image_urls, HttpImageFetcher};
use crate::kiro::models::{
    estimate_tokens, get_supported_effort_levels, kiro_model_to_public_model_id, normalize_kiro_model,
    public_display_name,
};
use crate::kiro::openai::{
    anthropic_error_type_to_openai, anthropic_stop_reason_to_openai, anthropic_tool_use_to_openai,
    openai_chat_completion, openai_chunk, openai_error_body, openai_model_entry,
    openai_models_list, openai_request_to_anthropic, openai_role_chunk, openai_sse_data,
    openai_usage_chunk, OPENAI_SSE_DONE,
};
use crate::kiro::responses::{
    build_responses_output, finish_responses_after_error, responses_completed_response,
    responses_request_to_anthropic, responses_usage, wants_reasoning_summary, ResponsesEmitter,
};
use crate::kiro::transform::{
    anthropic_message_response_with_tools, build_kiro_request, build_kiro_request_with_schema,
    RecoveredContent, TextToolRecoveryGuard, ToolRecoverySpec,
};
use crate::protocol_guard::{normalize_stop_reason, sanitize_protocol_text, ProtocolTextGuard};
use crate::diag::log as diag_log;

const MAX_REQUEST_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENT_REQUESTS: usize = 16;

/// 诊断日志里截断超长串（主要是请求体），避免 kiro-debug.log 被 1MB+ 的 body 撑爆。
/// 保留开头，便于定位是哪个字段/哪条消息过大。
fn truncate_for_log(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}\u{2026}[truncated {count} chars]\u{2026}")
}
/// 连续失败达到该阈值时，判定进入了「Claude Code 重试」状态，重试请求前先自检/恢复代理。
/// 阈值 = 1 表示首次失败后、下一次请求（往往就是第一次重试）前就恢复，最多浪费一次尝试。
const RETRY_HEALTH_THRESHOLD: usize = 1;
/// 自检恢复的最小间隔，避免高频失败时反复打 OIDC。
const RETRY_RECOVERY_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// 连续失败的有效时间窗：窗口外的失败不视为「正在重试」。
const RETRY_HEALTH_WINDOW: Duration = Duration::from_secs(30);
/// 等待 Kiro 首字节 / 事件间隙期间的心跳间隔。SSE 注释行，客户端必须忽略；
/// 防止连接长时间空转被 CC / 系统 idle timeout 掐断（「用着用着就超时」的根因之一）。
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
/// 完成响应可被同 body 请求重放的有效期。
const DEDUP_TTL: Duration = Duration::from_secs(300);
/// follower 等待同 body leader 的上限，与 Auth runtime 客户端的 1500s 总超时保持一致。
/// 测试通过 `acquire_with_limits` 注入更短时长，不缩短生产环境的正常生成窗口。
const DEDUP_FOLLOWER_WAIT: Duration = Duration::from_secs(1500);
/// 重放缓冲上限，超过则放弃缓冲（该请求不再可重放），避免内存膨胀。
const DEDUP_BUFFER_CAP: usize = 16 * 1024 * 1024;
/// 首字节前透明重试：上游首个数据块落地前的失败可安全重做整个请求 ——
/// 此时首帧未发、dedup 缓冲为空，客户端完全无感。只覆盖建连失败与首读失败；
/// 已开始外发后的中断仍按各管道现有逻辑收尾，避免重复内容。
const UPSTREAM_FIRST_BYTE_ATTEMPTS: usize = 3;
const UPSTREAM_FIRST_BYTE_BACKOFF: Duration = Duration::from_millis(500);

/// 代理自愈状态：跟踪连续失败（重试风暴），在重试请求前自检并恢复 token / ARN / 模型缓存。
///
/// 只做认证/控制面恢复，**不重放生成请求**，因此不会额外消耗 Kiro Credits——
/// 重试请求本身由 Claude Code 发出（必然生成一次），这里保证它带着有效凭据去打。
struct ProxyHealth {
    consecutive_failures: AtomicUsize,
    last_failure: Mutex<Option<Instant>>,
    recovery_lock: Mutex<()>,
    last_recovery: Mutex<Option<Instant>>,
}

impl ProxyHealth {
    fn new() -> Self {
        Self {
            consecutive_failures: AtomicUsize::new(0),
            last_failure: Mutex::new(None),
            recovery_lock: Mutex::new(()),
            last_recovery: Mutex::new(None),
        }
    }

    fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::SeqCst);
    }

    fn record_failure(&self) {
        self.consecutive_failures.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.last_failure.lock() {
            *guard = Some(Instant::now());
        }
    }

    /// 是否需要请求前自检：窗口内连续失败达到阈值（即很可能正被 Claude Code 重试）。
    fn needs_preflight(&self) -> bool {
        let count = self.consecutive_failures.load(Ordering::SeqCst);
        if count == 0 {
            return false;
        }
        let recent = self
            .last_failure
            .lock()
            .map(|g| {
                g.map(|t| t.elapsed() < RETRY_HEALTH_WINDOW)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !recent {
            self.consecutive_failures.store(0, Ordering::SeqCst);
            return false;
        }
        count >= RETRY_HEALTH_THRESHOLD
    }

    /// 请求前自检 + 恢复：强制刷新凭据、重拉 ARN / 模型缓存。
    /// 带互斥与冷却期，避免并发请求同时触发恢复；全部尽力而为，失败不阻断请求。
    fn run_preflight_recovery(&self, auth: &Auth) {
        let Ok(_guard) = self.recovery_lock.try_lock() else {
            return; // 已有请求正在恢复，跳过本次
        };
        let now = Instant::now();
        let within_cooldown = self
            .last_recovery
            .lock()
            .map(|g| {
                g.map(|t| now.duration_since(t) < RETRY_RECOVERY_MIN_INTERVAL)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if within_cooldown {
            return;
        }
        if let Ok(mut guard) = self.last_recovery.lock() {
            *guard = Some(now);
        }

        match auth.force_refresh("预检恢复") {
            Ok((true, _)) => eprintln!("[kiro] preflight recovery: credentials refreshed"),
            Ok((false, _)) => eprintln!("[kiro] preflight recovery: no refreshToken (env auth?)"),
            Err(e) => eprintln!("[kiro] preflight recovery: credential refresh failed: {e}"),
        }
        match auth.discover_profile_arn() {
            Ok(_) => {}
            Err(e) => eprintln!("[kiro] preflight recovery: discover_profile_arn failed: {e}"),
        }
        match auth.list_available_models() {
            Ok(_) => {}
            Err(e) => eprintln!("[kiro] preflight recovery: list_available_models failed: {e}"),
        }
    }
}

/// 同 body 请求的去重存储：同一 key 的 acquire 在 entries 锁内选出唯一 leader，
/// follower 等待 leader 的终态并重放完整 SSE，绝不再次穿透到 Kiro。
struct DedupStore {
    entries: Mutex<HashMap<u64, Arc<DedupEntry>>>,
}

#[derive(Clone, Debug)]
enum DedupStatus {
    InFlight,
    Completed { completed_at: Instant },
    Failed,
}

#[derive(Debug)]
struct DedupEntryState {
    buffer: Vec<u8>,
    status: DedupStatus,
    overflow: bool,
}

#[derive(Debug)]
struct DedupEntry {
    key: u64,
    state: Mutex<DedupEntryState>,
    changed: Condvar,
}

#[derive(Debug)]
enum DedupAcquire {
    Leader(Arc<DedupEntry>),
    Replay(Vec<u8>),
    Failed,
    TimedOut,
}

impl DedupStore {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// 同 body 请求的稳定指纹：以原始 Anthropic body 的紧凑 JSON 为准。
    /// 客户端重试/重发同一条消息时字节级一致，天然稳定。
    ///
    /// `protocol` 参与哈希是**必需**的：OpenAI 请求会先归一化成 Anthropic 结构再计算指纹，
    /// 因此「同一个语义请求经两种协议送达」会得到相同的 body。但两套入口写入 dedup buffer
    /// 的字节形状不同（Anthropic SSE 事件 vs OpenAI `chat.completion.chunk`），
    /// 若不加区分，follower 会把另一种协议格式的缓冲原样回放给客户端，导致解析失败。
    fn fingerprint(body: &Value, protocol: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        protocol.hash(&mut hasher);
        body.to_string().hash(&mut hasher);
        hasher.finish()
    }

    fn new_entry(key: u64) -> Arc<DedupEntry> {
        Arc::new(DedupEntry {
            key,
            state: Mutex::new(DedupEntryState {
                buffer: Vec::new(),
                status: DedupStatus::InFlight,
                overflow: false,
            }),
            changed: Condvar::new(),
        })
    }

    fn acquire(&self, key: u64) -> DedupAcquire {
        self.acquire_with_limits(key, DEDUP_FOLLOWER_WAIT, DEDUP_TTL)
    }

    /// 原子 acquire：entries 锁内只允许一个调用插入 InFlight；其他调用在该条目的
    /// Condvar 上等待。Failed、过期 Completed 和 overflow Completed 都先原子移除再竞选新 leader。
    fn acquire_with_limits(&self, key: u64, wait: Duration, ttl: Duration) -> DedupAcquire {
        let deadline = Instant::now() + wait;
        loop {
            let entry = {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                if entries.len() >= 64 {
                    entries.retain(|_, entry| {
                        let state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        match &state.status {
                            DedupStatus::InFlight => true,
                            DedupStatus::Completed { completed_at } => completed_at.elapsed() < ttl,
                            DedupStatus::Failed => false,
                        }
                    });
                }
                if let Some(entry) = entries.get(&key) {
                    Arc::clone(entry)
                } else {
                    let entry = Self::new_entry(key);
                    entries.insert(key, Arc::clone(&entry));
                    return DedupAcquire::Leader(entry);
                }
            };

            let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut waited_on_entry = false;
            loop {
                match &state.status {
                    DedupStatus::Completed { completed_at }
                        if completed_at.elapsed() < ttl
                            && !state.overflow
                            && !state.buffer.is_empty() =>
                    {
                        return DedupAcquire::Replay(state.buffer.clone());
                    }
                    DedupStatus::Completed { .. } | DedupStatus::Failed => {
                        drop(state);
                        self.remove_if_same(key, &entry);
                        if waited_on_entry {
                            // 已等待该 leader 的 follower 只观察终态，不会在本次请求中晋升并穿透上游。
                            return DedupAcquire::Failed;
                        }
                        // 新到请求遇到过期/不可重放终态时，可以在下一轮原子竞选 leader。
                        break;
                    }
                    DedupStatus::InFlight => {
                        waited_on_entry = true;
                        let now = Instant::now();
                        if now >= deadline {
                            return DedupAcquire::TimedOut;
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        let waited = entry.changed.wait_timeout(state, remaining);
                        let (next, timeout) = match waited {
                            Ok(result) => result,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        state = next;
                        if timeout.timed_out()
                            && matches!(&state.status, DedupStatus::InFlight)
                        {
                            return DedupAcquire::TimedOut;
                        }
                    }
                }
            }
        }
    }

    fn append(&self, entry: &DedupEntry, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(&state.status, DedupStatus::InFlight) || state.overflow {
            return;
        }
        let Some(next_len) = state.buffer.len().checked_add(bytes.len()) else {
            state.buffer.clear();
            state.overflow = true;
            return;
        };
        if next_len > DEDUP_BUFFER_CAP {
            // 丢弃 partial buffer，但保持 InFlight：follower 仍必须等 leader 结束，不能穿透。
            state.buffer.clear();
            state.overflow = true;
            return;
        }
        state.buffer.extend_from_slice(bytes);
    }

    /// 只有持有 leader entry 的 producer 可以完成该转换；终态不会被 Drop 或迟到写入覆盖。
    fn mark_completed(&self, entry: &DedupEntry) -> bool {
        let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(&state.status, DedupStatus::InFlight) {
            return false;
        }
        let overflow = state.overflow;
        state.status = DedupStatus::Completed {
            completed_at: Instant::now(),
        };
        entry.changed.notify_all();
        drop(state);
        // overflow 没有可重放结果；仅在 producer 已发布终态后移除，in-flight 期间绝不穿透。
        if overflow {
            self.remove_if_same(entry.key, entry);
        }
        true
    }

    /// Failed 会清空 partial buffer，避免之后任何路径把不完整响应复活为 Completed。
    fn mark_failed(&self, entry: &DedupEntry) -> bool {
        let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(&state.status, DedupStatus::InFlight) {
            return false;
        }
        state.buffer.clear();
        state.status = DedupStatus::Failed;
        entry.changed.notify_all();
        drop(state);
        // 已持有 Arc 的 follower 仍能观察 Failed；新请求可以原子竞选新的 leader。
        self.remove_if_same(entry.key, entry);
        true
    }

    fn remove_if_same(&self, key: u64, expected: &DedupEntry) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries
            .get(&key)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), expected))
        {
            entries.remove(&key);
        }
    }
}
#[derive(Debug)]
enum BodyReadError {
    TooLarge,
    Invalid(String),
}

struct RequestPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for RequestPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_request(active: &Arc<AtomicUsize>, limit: usize) -> Option<RequestPermit> {
    active
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            (current < limit).then_some(current + 1)
        })
        .ok()
        .map(|_| RequestPermit { active: Arc::clone(active) })
}

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    pub proxy_api_key: Option<String>,
    pub default_model: String,
    pub runtime_url: String,
    pub management_url: String,
    pub sso_cache_dir: PathBuf,
    pub profile_arn_override: Option<String>,
    /// 是否启用多账号按积分调度（生产 `true`；单测/仅环境变量凭据为 `false`）。
    pub multi_account: bool,
}

/// 运行中的代理句柄。
pub struct ProxyHandle {
    pub port: u16,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) thread: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Host 白名单校验：只有本机回环地址才算通过，否则返回**拒绝原因**。
///
/// 返回原因而不是 bool，是因为这里统一回 400 的写法曾经掩盖过真实原因：
/// reqwest 默认发送的 `Host: 127.0.0.1:<port>` 本来就合法，一旦判据或端口拆分
/// 出错，线上只会看到一个 400，完全看不出是哪个取值被拒。把实际取值带上，
/// 测试与日志里能直接定位，不必再加临时打印。
fn loopback_host_violation(host: &str) -> Option<String> {
    let host = host.trim();
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest).to_string()
    } else {
        host.split(':').next().unwrap_or(host).to_string()
    };
    if bare.is_empty() {
        return Some("Host header is empty".to_string());
    }
    if matches!(
        bare.as_str(),
        "127.0.0.1" | "localhost" | "::1" | "0:0:0:0:0:0:0:1"
    ) {
        None
    } else {
        Some(format!("host `{host}` is not a loopback address"))
    }
}

fn request_origin(request: &Request) -> Option<&str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv("origin"))
        .map(|header| header.value.as_str())
}

fn is_loopback_origin(origin: &str) -> bool {
    origin == "tauri://localhost"
        || origin == "http://tauri.localhost"
        || origin == "https://tauri.localhost"
        || origin.starts_with("http://localhost:")
        || origin.starts_with("https://localhost:")
        || origin.starts_with("http://127.0.0.1:")
        || origin.starts_with("https://127.0.0.1:")
        || origin.starts_with("http://[::1]:")
        || origin.starts_with("https://[::1]:")
}

/// 仅对本机来源回显 CORS 头；其余（原生客户端无 Origin / 恶意跨源）一律不发。
/// 任意网页便无法读取本地代理的响应（DNS rebinding 已由 Host 校验拦截）。
fn cors_headers_for(request: &Request) -> Vec<Header> {
    let Some(origin) = request_origin(request) else {
        return Vec::new();
    };
    if !is_loopback_origin(origin) {
        return Vec::new();
    }
    vec![
        Header::from_bytes("Access-Control-Allow-Origin", origin).expect("valid header"),
        Header::from_bytes("Vary", "Origin").expect("valid header"),
    ]
}

/// 尝试绑定端口（被占用时自动 +1，最多试 20 个）。
fn bind_server(host: &str, port: u16) -> Result<(Server, u16), String> {
    for offset in 0..20u16 {
        let candidate = port.saturating_add(offset);
        match Server::http(format!("{host}:{candidate}")) {
            Ok(server) => return Ok((server, candidate)),
            Err(_) => continue,
        }
    }
    Err(format!("Failed to bind Kiro proxy on {host}:{port} (tried 20 ports)"))
}

/// 启动代理服务器，返回句柄。绑定失败会报错。
pub fn start_proxy(mut config: ProxyConfig) -> Result<ProxyHandle, String> {
    let (server, port) = bind_server(&config.host, config.port)?;
    config.port = port;

    let router = Arc::new(AccountRouter::new(
        config.multi_account,
        config.sso_cache_dir.clone(),
        config.profile_arn_override.clone(),
        config.runtime_url.clone(),
        config.management_url.clone(),
    ));

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let thread_config = config.clone();
    let active_requests = Arc::new(AtomicUsize::new(0));
    let warmup_router = Arc::clone(&router);
    let health = Arc::new(ProxyHealth::new());
    let dedup = Arc::new(DedupStore::new());

    let handle = thread::spawn(move || {
        loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            match server.recv_timeout(Duration::from_millis(200)) {
                Ok(Some(request)) => {
                    let router = router.clone();
                    let config = thread_config.clone();
                    let health = Arc::clone(&health);
                    let dedup = Arc::clone(&dedup);
                    let active_requests = Arc::clone(&active_requests);
                    thread::spawn(move || {
                        handle_request(
                            request,
                            &config,
                            &router,
                            health,
                            dedup,
                            active_requests,
                        );
                    });
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    });

    // 后台预热 profile ARN 与可用模型列表，避免冷缓存时首条请求在热路径上等管理面网络调用。
    // 无凭据时这些调用立即返回，不产生网络开销。
    {
        thread::spawn(move || {
            let warmup_auth = warmup_router.default_auth();
            match warmup_auth.discover_profile_arn() {
                Ok(_) => {}
                Err(e) => eprintln!("[kiro] warmup discover_profile_arn failed: {e}"),
            }
            match warmup_auth.list_available_models() {
                Ok(_) => {}
                Err(e) => eprintln!("[kiro] warmup list_available_models failed: {e}"),
            }
        });
    }

    Ok(ProxyHandle { port, stop, thread: Some(handle) })
}

// ============ 路由 ============

/// 请求目标可能是 origin-form（`/v1/messages`）或 absolute-form
/// （`http://127.0.0.1:39871/v1/messages`）。
///
/// 客户端配置了 HTTP 代理（`HTTP_PROXY`）时，reqwest 等库会按 RFC 9112 §3.2.2 发送
/// absolute-form；同一规范要求服务端必须接受该形态。这里统一还原为 origin-form 再做路由匹配，
/// 否则会因路径带 scheme/authority 而落到 404。
fn normalize_request_target(url: &str) -> &str {
    let bytes = url.as_bytes();
    let scheme_len = [b"http://" as &[u8], b"https://"]
        .into_iter()
        .find(|scheme| bytes.len() > scheme.len() && bytes[..scheme.len()].eq_ignore_ascii_case(scheme))
        .map(<[u8]>::len);
    let Some(scheme_len) = scheme_len else {
        return url;
    };
    match url[scheme_len..].find('/') {
        Some(index) => &url[scheme_len + index..],
        // 只有 authority、没有路径（如 "http://127.0.0.1:39871"）等价于根路径
        None => "/",
    }
}

fn handle_request(
    request: Request,
    config: &ProxyConfig,
    router: &Arc<AccountRouter>,
    health: Arc<ProxyHealth>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    // Host 校验：仅接受本机回环地址，阻断 DNS rebinding（浏览器把恶意域名解析到 127.0.0.1）
    let host_value = request
        .headers()
        .iter()
        .find(|header| header.field.equiv("host"))
        .map(|header| header.value.as_str().to_string());
    if let Some(violation) = host_value
        .as_deref()
        .map(loopback_host_violation)
        .unwrap_or_else(|| Some("Host header is missing".to_string()))
    {
        return error_response(
            request,
            400,
            &format!("Invalid Host header: {violation}"),
            "invalid_request_error",
        );
    }
    // Origin 校验：非本机来源直接拒绝
    if let Some(origin) = request_origin(&request) {
        if !is_loopback_origin(origin) {
            return error_response(
                request,
                403,
                "Cross-origin requests are not allowed.",
                "invalid_request_error",
            );
        }
    }

    let method = request.method().clone();
    let url = request.url().to_string();
    let target = normalize_request_target(&url);
    let path = target.split('?').next().unwrap_or(target).to_string();

    if method == Method::Options {
        let mut response = Response::from_string("")
            .with_status_code(StatusCode(204))
            .with_header(Header::from_bytes("Access-Control-Allow-Methods", "GET,POST,OPTIONS").unwrap())
            .with_header(Header::from_bytes("Access-Control-Allow-Headers", "content-type,x-api-key,authorization").unwrap());
        for header in cors_headers_for(&request) {
            response = response.with_header(header);
        }
        let _ = request.respond(response);
        return;
    }

    match (method.clone(), path.as_str()) {
        (Method::Get, "/") | (Method::Get, "/health") => {
            let auth = router.default_auth();
            handle_health(request, config, &auth)
        }
        // Anthropic 兼容入口：/anthropic 前缀（界面给出的接入地址带这个前缀）与
        // 根路径（旧地址，保留兼容）指向同一批 handler。
        (Method::Get, "/v1/models") | (Method::Get, "/anthropic/v1/models") => {
            let auth = router.default_auth();
            handle_models(request, config, &auth)
        }
        (Method::Post, "/v1/messages/count_tokens") | (Method::Post, "/anthropic/v1/messages/count_tokens") => {
            handle_count_tokens(request, config)
        }
        (Method::Post, "/v1/messages") | (Method::Post, "/anthropic/v1/messages") => handle_messages(
            request,
            config,
            router,
            health,
            dedup,
            active_requests,
        ),
        // OpenAI 兼容入口：与 Anthropic 路径共用中间层，仅入参/出参形状不同
        (Method::Get, "/openai/v1/models") => {
            let auth = router.default_auth();
            handle_openai_models(request, config, &auth)
        }
        (Method::Post, "/openai/v1/chat/completions") => handle_openai_chat_completions(
            request,
            config,
            router,
            health,
            dedup,
            active_requests,
        ),
        (Method::Post, "/openai/v1/responses") => handle_openai_responses(
            request,
            config,
            router,
            health,
            dedup,
            active_requests,
        ),
        _ => {
            // 404 的信封形状按路径前缀区分，避免 OpenAI SDK 收到 Anthropic 形状后解析失败
            if path.starts_with("/openai/") {
                openai_error_response(
                    request,
                    404,
                    &format!("No route for {method} {path}"),
                    "invalid_request_error",
                );
            } else {
                let body = json!({ "type": "error", "error": { "type": "invalid_request_error", "message": format!("No route for {method} {path}") } });
                json_response(request, 404, &body);
            }
        }
    }
}

// ============ 辅助 ============

fn check_proxy_auth(request: &Request, config: &ProxyConfig) -> bool {
    let Some(key) = config.proxy_api_key.as_deref() else {
        return false;
    };
    let mut has_x_api_key = false;
    let mut has_bearer = false;
    for header in request.headers() {
        if header.field.equiv("x-api-key") {
            has_x_api_key = has_x_api_key || header.value.as_str() == key;
        }
        if header.field.equiv("authorization") {
            has_bearer = has_bearer || header.value.as_str() == format!("Bearer {key}");
        }
    }
    has_x_api_key || has_bearer
}

fn read_json_body(request: &mut Request) -> Result<Value, BodyReadError> {
    if request.body_length().is_some_and(|length| length > MAX_REQUEST_BODY_BYTES) {
        return Err(BodyReadError::TooLarge);
    }
    let mut body = Vec::new();
    request
        .as_reader()
        .take((MAX_REQUEST_BODY_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|e| BodyReadError::Invalid(e.to_string()))?;
    if body.len() > MAX_REQUEST_BODY_BYTES {
        return Err(BodyReadError::TooLarge);
    }
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&body).map_err(|e| BodyReadError::Invalid(e.to_string()))
}

fn respond_body_error(request: Request, error: BodyReadError) {
    match error {
        BodyReadError::TooLarge => error_response(
            request,
            413,
            "Request body exceeds the configured limit.",
            "request_too_large",
        ),
        BodyReadError::Invalid(message) => error_response(
            request,
            400,
            &format!("Invalid JSON body: {message}"),
            "invalid_request_error",
        ),
    }
}

fn json_response(request: Request, status: u16, body: &Value) {
    json_response_with(request, status, body, Vec::new());
}

/// 带额外响应头的 JSON 响应。
///
/// 目前唯一的用途是「模型被替换」时把实际模型回给客户端（见 [`ModelChoice::headers`]）。
/// 单独开一个入参而不是让每个调用点自己拼 Response：CORS 头与 Content-Type 只该有一处。
fn json_response_with(request: Request, status: u16, body: &Value, extra: Vec<Header>) {
    let data = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    let mut response = Response::from_string(data)
        .with_status_code(StatusCode(status))
        .with_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap());
    for header in extra {
        response = response.with_header(header);
    }
    for header in cors_headers_for(&request) {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}

fn error_response(request: Request, status: u16, message: &str, error_type: &str) {
    let body = json!({ "type": "error", "error": { "type": error_type, "message": message } });
    json_response(request, status, &body);
}

/// OpenAI 形状的错误响应。
///
/// `error_type` 传 Anthropic 侧取值（如 `api_error`），这里统一映射成 OpenAI 的 type，
/// 调用点因此可以复用同一套语义标签，不必在两处维护映射表。
fn openai_error_response(request: Request, status: u16, message: &str, error_type: &str) {
    let body = openai_error_body(message, anthropic_error_type_to_openai(error_type));
    json_response(request, status, &body);
}

fn sse_event(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// 在已发送 `message_start` 后的失败收尾。
///
/// Claude Code 若只收到 error + message_stop、没有 message_delta，
/// 会以 `stop_reason=null` + `result_type=user` 报 `[ede_diagnostic]`。
/// 这里把错误表示成普通文本块后正常 message_delta/message_stop 收尾。
/// `error` SSE 是终端事件，不能先发送它再继续补文本或 message_stop。
fn finish_sse_after_error(mut send: impl FnMut(String), message: &str) {
    let error_text = if message.trim().is_empty() {
        "API Error: upstream request failed".to_string()
    } else if message.trim().starts_with("API Error:") {
        message.trim().to_string()
    } else {
        format!("API Error: {message}")
    };

    let mut started = false;
    let mut out = String::new();
    emit_text_block_sse(&mut started, 0, &error_text, &mut out);
    if !out.is_empty() {
        send(out);
        send(sse_event(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": 0 }),
        ));
    }

    send(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
            "usage": { "output_tokens": estimate_tokens(&error_text) },
        }),
    ));
    send(sse_event("message_stop", &json!({ "type": "message_stop" })));
}

fn emit_sse_message_delta_stop(mut send: impl FnMut(String), stop_reason: &str, output_tokens: i64) {
    send(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": null },
            "usage": { "output_tokens": output_tokens },
        }),
    ));
    send(sse_event("message_stop", &json!({ "type": "message_stop" })));
}

/// 把 mpsc 字节块适配成 Read，供 tiny_http 以 chunked 方式边写边发。
struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    current: Vec<u8>,
    pos: usize,
    eof: bool,
    /// 只表示下游连接不可再写；不得参与 dedup 的 producer 终态转换。
    client_gone: Option<Arc<AtomicBool>>,
}

impl Drop for ChannelReader {
    fn drop(&mut self) {
        // 正常 EOF 和客户端断开都会 Drop reader。这里只停止向下游 tx 写入；producer 继续读完
        // 上游并缓冲，随后独占 InFlight -> Completed/Failed。
        if let Some(gone) = &self.client_gone {
            gone.store(true, Ordering::Release);
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos < self.current.len() {
                let n = std::cmp::min(buf.len(), self.current.len() - self.pos);
                buf[..n].copy_from_slice(&self.current[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(chunk) if chunk.is_empty() => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(chunk) => {
                    self.current = chunk;
                    self.pos = 0;
                }
                Err(_) => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
    }
}
fn map_kiro_stop_reason(stop_reason: &str) -> String {
    match stop_reason {
        "TOOL_USE" => "tool_use".to_string(),
        "MAX_TOKENS" => "max_tokens".to_string(),
        _ => "end_turn".to_string(),
    }
}

/// 回合收尾时「一条可见内容都没有」的交代文案。
///
/// **思考块不算可见内容**：客户端只把正文与工具调用当成回答，只有 reasoning 的回合在界面上
/// 就是一片空白 —— WorkBuddy 上表现为「已完成 54s + 查看所有产物」，用户看不到模型说了什么。
/// 所以宁可补一条说明，也不静默收尾。
///
/// 优先级按「解释力」排：被丢弃的工具调用 > 协议泄漏 > 上游声称用工具却没用 > 只有思考 > 彻底空。
fn empty_turn_fallback(
    stop_reason: &str,
    protocol_leak: bool,
    had_thinking: bool,
    dropped_tool: Option<&str>,
) -> String {
    if let Some(tool) = dropped_tool {
        // `tool` 已是「名字 + 丢弃原因」的完整说明，别再自己拼原因：缺 id 的调用
        // 名字其实声明过，写成「undeclared」是错的。
        return format!("API Error: model called tool {tool}, but the call could not be delivered");
    }
    if protocol_leak {
        return "API Error: response interrupted by protocol leak".to_string();
    }
    if stop_reason == "tool_use" {
        return "API Error: upstream claimed tool_use but returned no tool call".to_string();
    }
    if had_thinking {
        return "API Error: upstream returned reasoning only, no reply text".to_string();
    }
    "API Error: empty assistant response".to_string()
}

/// 记录一条被丢弃的工具调用。缺 id / 名字没在请求里声明时无法交给客户端执行，
/// 只能丢弃 —— 但必须留痕：整轮若因此什么都不剩，收尾靠它说明「为什么没有输出」。
fn note_dropped_tool(slot: &mut Option<String>, name: &str, missing_id: bool) {
    let label = if name.is_empty() { "<unnamed>" } else { name };
    let reason = if missing_id {
        "no call id"
    } else {
        "not declared in request"
    };
    diag_log(&format!("[tool-call-dropped] name={label} reason={reason}"));
    slot.get_or_insert_with(|| format!("\"{label}\" ({reason})"));
}

fn emit_text_block_sse(started: &mut bool, index: usize, text: &str, out: &mut String) {
    if text.is_empty() {
        return;
    }
    if !*started {
        out.push_str(&sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": { "type": "text", "text": "" },
            }),
        ));
        *started = true;
    }
    out.push_str(&sse_event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "text_delta", "text": text },
        }),
    ));
}

fn emit_tool_blocks_sse(blocks: &[Value], block_counter: &mut usize, out: &mut String) {
    for block in blocks {
        let index = *block_counter;
        *block_counter += 1;
        let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let tool_id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
        out.push_str(&sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": { "type": "tool_use", "id": tool_id, "name": name, "input": {} },
            }),
        ));
        out.push_str(&sse_event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": index,
                "delta": { "type": "input_json_delta", "partial_json": input.to_string() },
            }),
        ));
        out.push_str(&sse_event(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": index }),
        ));
    }
}

/// 实时转发上游增量：不做人为 sleep，避免“假流式拖慢”。
fn send_text_immediate(started: &mut bool, index: usize, text: &str, mut send: impl FnMut(String)) {
    let mut out = String::new();
    emit_text_block_sse(started, index, text, &mut out);
    if !out.is_empty() {
        send(out);
    }
}

fn ensure_text_block_index(
    text_block_index: &mut Option<usize>,
    block_counter: &mut usize,
) -> usize {
    *text_block_index.get_or_insert_with(|| {
        let index = *block_counter;
        *block_counter += 1;
        index
    })
}

fn emit_thinking_start_sse(index: usize, mut send: impl FnMut(String)) {
    send(sse_event(
        "content_block_start",
        &json!({
            "type": "content_block_start",
            "index": index,
            "content_block": { "type": "thinking", "thinking": "" },
        }),
    ));
}

fn emit_thinking_delta_sse(index: usize, text: &str, mut send: impl FnMut(String)) {
    if text.is_empty() {
        return;
    }
    send(sse_event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "thinking_delta", "thinking": text },
        }),
    ));
}

fn close_thinking_block_sse(
    thinking_started: &mut bool,
    thinking_index: Option<usize>,
    signature: &Option<String>,
    mut send: impl FnMut(String),
) {
    if !*thinking_started {
        return;
    }
    let index = thinking_index.unwrap_or(0);
    if let Some(sig) = signature {
        if !sig.is_empty() {
            send(sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "signature_delta", "signature": sig },
                }),
            ));
        }
    }
    send(sse_event(
        "content_block_stop",
        &json!({ "type": "content_block_stop", "index": index }),
    ));
    *thinking_started = false;
}

#[derive(Debug)]
struct NativeToolBlock {
    id: String,
    name: String,
    input_json: String,
    object_input: Option<Value>,
    open: bool,
}

impl NativeToolBlock {
    fn finish(&mut self) -> Option<Value> {
        self.open = false;
        let input = if let Some(value) = self.object_input.clone() {
            value
        } else if self.input_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(&self.input_json).ok()?
        };
        if !input.is_object() {
            return None;
        }
        Some(json!({
            "type": "tool_use",
            "id": self.id,
            "name": self.name,
            "input": input,
        }))
    }
}

#[derive(Debug)]
enum NativeToolUpdate {
    Pending,
    Complete(Value),
    Invalid,
}

fn new_native_tool_block(tool_id: &str, name: &str) -> Option<NativeToolBlock> {
    let id = tool_id.trim();
    let name = name.trim();
    if id.is_empty() || name.is_empty() {
        return None;
    }
    Some(NativeToolBlock {
        id: id.to_string(),
        name: name.to_string(),
        input_json: String::new(),
        object_input: None,
        open: true,
    })
}

/// 在代理内累计完整工具输入；只有最终 JSON 是对象时才返回完整 tool_use 块。
/// 这样残缺 JSON、迟到 delta 和重复 stop 永远不会泄漏给 Claude Code。
fn update_native_tool(
    block: &mut NativeToolBlock,
    input: Option<&Value>,
    is_stop: bool,
) -> NativeToolUpdate {
    if !block.open {
        return NativeToolUpdate::Pending;
    }
    match input {
        Some(Value::String(chunk)) if !chunk.is_empty() => block.input_json.push_str(chunk),
        Some(value) if value.is_object() => block.object_input = Some(value.clone()),
        _ => {}
    }
    if !is_stop {
        return NativeToolUpdate::Pending;
    }

    match block.finish() {
        Some(value) => NativeToolUpdate::Complete(value),
        None => NativeToolUpdate::Invalid,
    }
}

/// 原生工具入参归一化：直接合法就用原值；被 antml 残片污染时尝试重建后再校验。
///
/// **不会因为「入参不合规」丢掉整轮**。本校验器对 schema 的理解永远可能落后于客户端
/// （新关键字、新工具），而客户端自己会做权威校验：单条工具报错是可恢复的（模型能读到错误并
/// 重试），整轮被替换成 "model returned an incomplete tool call" 则不可恢复。
/// 因此这里只做「能修就修、修不了就原样放行」，结构性残缺（JSON 解析不出对象、上游没给 stop、
/// 工具名未声明）仍在调用方按不完整工具处理。
fn normalize_native_tool_input(spec: &ToolRecoverySpec, tool: &mut Value) {
    let name = tool.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let input = tool.get("input").cloned().unwrap_or(Value::Null);
    if spec.validates_input(&name, &input) {
        return;
    }
    if !spec.analyzes_schema(&name) {
        // 声明里的 schema 用了本校验器不认识的写法（未知关键字等）：无法断言入参非法。
        diag_log(&format!("[tool-schema-unsupported] name={name}"));
        return;
    }
    if let Some(repaired) = spec.repair_polluted_input(&name, &input) {
        if let Some(object) = tool.as_object_mut() {
            object.insert("input".to_string(), repaired);
        }
        return;
    }
    diag_log(&format!(
        "[tool-input-unverified] name={name} input={}",
        truncate_for_log(&input.to_string(), 600)
    ));
}

fn emit_fallback_text_block_sse(
    block_counter: &mut usize,
    text: &str,
    mut send: impl FnMut(String),
) {
    if text.trim().is_empty() {
        return;
    }
    let mut started = false;
    let index = *block_counter;
    *block_counter += 1;
    let mut out = String::new();
    emit_text_block_sse(&mut started, index, text, &mut out);
    if out.is_empty() {
        return;
    }
    send(out);
    send(sse_event(
        "content_block_stop",
        &json!({ "type": "content_block_stop", "index": index }),
    ));
}

/// 解析上游 Event Stream，边收边推 Anthropic SSE。返回是否干净结束（流是否被完整读完）。
fn pipe_kiro_body_to_anthropic_sse(
    mut reader: impl Read,
    recovery_spec: ToolRecoverySpec,
    mut send: impl FnMut(String),
) -> bool {
    let mut parser = IncrementalEventStream::new();
    let mut read_buf = [0u8; 8192];
    let mut full_text = String::new();
    let mut text_started = false;
    let mut text_block_index: Option<usize> = None;
    let mut thinking_started = false;
    let mut thinking_block_index: Option<usize> = None;
    let mut thinking_signature: Option<String> = None;
    let mut saw_native_tool = false;
    let mut emitted_tool_use = false;
    let mut invalid_native_tool = false;
    let mut dropped_tool: Option<String> = None;
    let mut block_counter = 0usize;
    let mut native_tool_blocks: HashMap<String, NativeToolBlock> = HashMap::new();
    let mut native_tool_order: Vec<String> = Vec::new();
    let mut completed_native_tools: HashMap<String, Value> = HashMap::new();
    let mut stop_reason = "end_turn".to_string();
    let mut protocol_guard = ProtocolTextGuard::default();
    // 仅恢复请求声明过的工具；普通前缀即时发送，首个 JSON 候选起缓冲以保持片段顺序。
    let mut text_tool_guard = TextToolRecoveryGuard::new(recovery_spec.clone());

    loop {
        let n = match reader.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                // 已 message_start：用文本/message_delta 正常收尾；不能先发终端 error 再补事件。
                let msg = format!("读取 Kiro 流失败: {e}");
                let had_assistant_content =
                    text_started || thinking_started || emitted_tool_use || !full_text.is_empty();
                close_thinking_block_sse(
                    &mut thinking_started,
                    thinking_block_index,
                    &thinking_signature,
                    &mut send,
                );
                if text_started {
                    let index = text_block_index.unwrap_or(0);
                    send(sse_event(
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": index }),
                    ));
                }
                for block in native_tool_blocks.values_mut() {
                    block.open = false;
                }
                // 若本轮尚未产出任何助手内容，补一条 API Error 文本，避免 result_type=user
                if !had_assistant_content {
                    emit_fallback_text_block_sse(
                        &mut block_counter,
                        &format!("API Error: {msg}"),
                        &mut send,
                    );
                }
                emit_sse_message_delta_stop(&mut send, "end_turn", estimate_tokens(&full_text));
                return false;
            }
        };

        for event in parser.push(&read_buf[..n]) {
            match event.event_type.as_str() {
                "reasoningContentEvent" => {
                    let (text, signature) = extract_reasoning_parts(&event.payload);
                    if signature.is_some() {
                        thinking_signature = signature;
                    }
                    if text.is_empty() {
                        continue;
                    }
                    if !thinking_started {
                        let index = block_counter;
                        block_counter += 1;
                        thinking_block_index = Some(index);
                        emit_thinking_start_sse(index, &mut send);
                        thinking_started = true;
                    }
                    let index = thinking_block_index.unwrap_or(0);
                    emit_thinking_delta_sse(index, &text, &mut send);
                }
                "assistantResponseEvent" => {
                    let Some(raw_chunk) = event.payload.get("content").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if raw_chunk.is_empty() {
                        continue;
                    }
                    let chunk = protocol_guard.push(raw_chunk);
                    if chunk.is_empty() {
                        continue;
                    }
                    full_text.push_str(&chunk);

                    let visible = text_tool_guard.push(&chunk);
                    if visible.is_empty() {
                        continue;
                    }

                    close_thinking_block_sse(
                        &mut thinking_started,
                        thinking_block_index,
                        &thinking_signature,
                        &mut send,
                    );
                    let index = ensure_text_block_index(&mut text_block_index, &mut block_counter);
                    send_text_immediate(&mut text_started, index, &visible, &mut send);
                }
                "toolUseEvent" => {
                    let name = event
                        .payload
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let tool_id = event
                        .payload
                        .get("toolUseId")
                        .or_else(|| event.payload.get("tool_use_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    // 与 OpenAI 通道同一取舍：缺 id 的调用只能丢，但必须留痕 ——
                    // 整轮可能因此什么都不剩，收尾要靠它说明「为什么没有输出」。
                    if tool_id.is_empty() {
                        note_dropped_tool(&mut dropped_tool, &name, true);
                        continue;
                    }

                    if !native_tool_blocks.contains_key(&tool_id) {
                        // 同上：只对**新登记的 id** 校验名字，已登记 id 的增量常常不带 name。
                        if !recovery_spec.declares(&name) {
                            note_dropped_tool(&mut dropped_tool, &name, false);
                            continue;
                        }
                        let Some(block) = new_native_tool_block(&tool_id, &name) else {
                            note_dropped_tool(&mut dropped_tool, &name, false);
                            continue;
                        };
                        native_tool_order.push(tool_id.clone());
                        native_tool_blocks.insert(tool_id.clone(), block);
                        saw_native_tool = true;
                    }

                    let is_stop = event
                        .payload
                        .get("stop")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let Some(block) = native_tool_blocks.get_mut(&tool_id) else {
                        continue;
                    };
                    if !name.is_empty() && block.name != name {
                        invalid_native_tool = true;
                        block.open = false;
                        continue;
                    }
                    match update_native_tool(block, event.payload.get("input"), is_stop) {
                        NativeToolUpdate::Pending => {}
                        NativeToolUpdate::Complete(mut tool) => {
                            normalize_native_tool_input(&recovery_spec, &mut tool);
                            completed_native_tools.insert(tool_id.clone(), tool);
                        }
                        NativeToolUpdate::Invalid => invalid_native_tool = true,
                    }
                }
                "metadataEvent" => {
                    if let Some(reason) = event.payload.get("stopReason").and_then(|v| v.as_str()) {
                        stop_reason = map_kiro_stop_reason(reason);
                    }
                }
                _ => {}
            }
        }
    }

    let event_stream_clean = parser.finish();
    if !event_stream_clean {
        stop_reason = "max_tokens".to_string();
    }

    let trailing_text = protocol_guard.finish();
    if !trailing_text.is_empty() {
        full_text.push_str(&trailing_text);
        let visible = text_tool_guard.push(&trailing_text);
        if !visible.is_empty() {
            close_thinking_block_sse(
                &mut thinking_started,
                thinking_block_index,
                &thinking_signature,
                &mut send,
            );
            let index = ensure_text_block_index(&mut text_block_index, &mut block_counter);
            send_text_immediate(&mut text_started, index, &visible, &mut send);
        }
    }

    let recovered_finish = text_tool_guard.finish();
    if recovered_finish.incomplete_tool {
        stop_reason = "max_tokens".to_string();
    }

    close_thinking_block_sse(
        &mut thinking_started,
        thinking_block_index,
        &thinking_signature,
        &mut send,
    );

    // 上游可能省略 toolUseEvent.stop；EOF 时仍验证完整 JSON 和请求 schema。
    for tool_id in &native_tool_order {
        let Some(block) = native_tool_blocks.get_mut(tool_id) else {
            invalid_native_tool = true;
            continue;
        };
        if block.open {
            match block.finish() {
                Some(mut tool) => {
                    normalize_native_tool_input(&recovery_spec, &mut tool);
                    completed_native_tools.insert(tool_id.clone(), tool);
                }
                None => invalid_native_tool = true,
            }
        }
    }

    let ordered_native_tools = native_tool_order
        .iter()
        .filter_map(|tool_id| completed_native_tools.get(tool_id).cloned())
        .collect::<Vec<_>>();

    // 保留恢复片段的原始次序：工具前后的正文分别占用单调递增的 text block。
    for part in recovered_finish.parts {
        match part {
            RecoveredContent::Text(text) if !text.is_empty() => {
                let index = ensure_text_block_index(&mut text_block_index, &mut block_counter);
                send_text_immediate(&mut text_started, index, &text, &mut send);
            }
            RecoveredContent::Tool(tool) => {
                if ordered_native_tools
                    .iter()
                    .any(|native| recovery_spec.is_native_mirror(&tool, native))
                {
                    continue;
                }
                if text_started {
                    let index = text_block_index.unwrap_or(0);
                    send(sse_event(
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": index }),
                    ));
                    text_started = false;
                    text_block_index = None;
                }
                let mut out = String::new();
                emit_tool_blocks_sse(&[tool], &mut block_counter, &mut out);
                if !out.is_empty() {
                    send(out);
                    emitted_tool_use = true;
                    stop_reason = "tool_use".to_string();
                }
            }
            RecoveredContent::Text(_) => {}
        }
    }
    if text_started {
        let index = text_block_index.unwrap_or(0);
        send(sse_event(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": index }),
        ));
        // 这里不再清 `text_block_index`：后面只用 `text_started` 判断「发过正文没有」，
        // 清空只会让收尾那一步看不到事实（早期就是因此误判成空回合）。
    }

    // 原生工具整轮均合法后才按首次出现顺序发出；不同 ID 的相同参数调用仍各自保留。
    if saw_native_tool
        && !invalid_native_tool
        && ordered_native_tools.len() == native_tool_order.len()
        && !ordered_native_tools.is_empty()
    {
        let mut out = String::new();
        emit_tool_blocks_sse(&ordered_native_tools, &mut block_counter, &mut out);
        if !out.is_empty() {
            send(out);
            emitted_tool_use = true;
            stop_reason = "tool_use".to_string();
        }
    }

    // 可见内容 = 正文块 或 工具块。**思考块不算**：它只是模型的草稿，客户端不把它当回答，
    // 只有推理的回合在界面上就是空白。判据用「已发出的块」而不是 `full_text` ——
    // 文本可能被协议守卫截断或被工具恢复吞掉，那时上游说了、用户却看不到。
    //
    // 判据必须是 `text_started`，不能是 `text_block_index`：上面关闭正文块时已经把它置空，
    // 用索引判断会让**每个纯文本回合**都被认成空回合，结尾多出一段
    // "API Error: empty assistant response"。
    let had_visible_content = emitted_tool_use || text_started;

    // 无效工具输入即使前面有思考/正文，也追加一条合法文本错误并以 end_turn 收尾。
    if invalid_native_tool {
        emit_fallback_text_block_sse(
            &mut block_counter,
            "API Error: model returned an incomplete tool call",
            &mut send,
        );
        stop_reason = "end_turn".to_string();
    } else if !had_visible_content {
        let fallback = empty_turn_fallback(
            &stop_reason,
            protocol_guard.detected(),
            thinking_block_index.is_some() || thinking_signature.is_some(),
            dropped_tool.as_deref(),
        );
        emit_fallback_text_block_sse(&mut block_counter, &fallback, &mut send);
    }

    let final_stop =
        normalize_stop_reason(&stop_reason, emitted_tool_use, protocol_guard.detected());

    send(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": { "stop_reason": final_stop, "stop_sequence": null },
            "usage": { "output_tokens": estimate_tokens(&full_text) },
        }),
    ));
    send(sse_event("message_stop", &json!({ "type": "message_stop" })));
    event_stream_clean
}

/// 解析上游 Event Stream，边收边推 OpenAI SSE（`chat.completion.chunk`）。
/// 返回是否干净结束（流是否被完整读完）。
///
/// 与 `pipe_kiro_body_to_anthropic_sse` 的差异，集中在 OpenAI 协议的三个特点上：
///
/// 1. **没有独立的事件类型**。Anthropic 用 `content_block_start/delta/stop` 显式管理块，
///    OpenAI 只有 `delta` 字段，靠它里面出现什么键来判断当前在推送什么。
///    因此这里把 Anthropic 的「块」折叠成 delta：正文 → `{"content": …}`，
///    思维链 → `{"reasoning_content": …}`，工具调用 → `{"tool_calls":[{…}]}`。
/// 2. **工具入参必须是字符串**。`arguments` 要逐字符累加地发（`function.arguments` 是
///    JSON 文本流），因此不能等工具组装完成再发 —— 但上游「参数可能不完整/被污染」
///    的判定又必须等整轮结束。这里采用业界通行做法：**先按增量发，若整轮结束时判定
///    工具非法，则回退成一条错误正文**（`invalid_native_tool` 分支）。
/// 3. **结束只有 finish_reason + `[DONE]`**，没有 message_delta/message_stop。
///
/// 文本侧的协议泄漏清洗、antml 工具恢复全部沿用与 Anthropic 路径相同的构件，
/// 保证两种协议下模型输出的处置结果一致。
fn pipe_kiro_body_to_openai_sse(
    mut reader: impl Read,
    recovery_spec: ToolRecoverySpec,
    chat_id: &str,
    response_model: &str,
    mut send: impl FnMut(String),
) -> bool {
    let mut parser = IncrementalEventStream::new();
    let mut read_buf = [0u8; 8192];
    let mut full_text = String::new();
    let mut thinking_started = false;
    let mut stop_reason = "end_turn".to_string();
    let mut protocol_guard = ProtocolTextGuard::default();
    let mut text_tool_guard = TextToolRecoveryGuard::new(recovery_spec.clone());

    // 原生工具：按 id 聚合，逐块累加 arguments 文本并即时外发。
    // `emitted_any_tool_call` 用于最终把 finish_reason 定为 tool_calls。
    let mut tool_blocks: HashMap<String, OpenAiToolBlock> = HashMap::new();
    let mut tool_order: Vec<String> = Vec::new();
    let mut emitted_any_tool_call = false;
    // `full_text` 记的是「上游说了什么」，`emitted_text` 记的是「我们真的发了什么」。
    // 收尾判空只能用后者：文本一旦被协议守卫截断或被工具恢复吞掉，前者非空而用户什么也看不到。
    let mut emitted_text = false;
    let mut dropped_tool: Option<String> = None;

    loop {
        let n = match reader.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let msg = format!("读取 Kiro 流失败: {e}");
                let had_content = !full_text.is_empty() || emitted_any_tool_call;
                if !had_content {
                    send(openai_sse_data(&openai_chunk(
                        chat_id,
                        response_model,
                        json!({ "content": format!("API Error: {msg}") }),
                        None,
                    )));
                }
                for block in tool_blocks.values_mut() {
                    block.invalid = true;
                }
                send(openai_sse_data(&openai_chunk(
                    chat_id,
                    response_model,
                    json!({}),
                    Some(anthropic_stop_reason_to_openai("end_turn")),
                )));
                send(openai_sse_data(&openai_usage_chunk(
                    chat_id,
                    response_model,
                    estimate_tokens(&full_text),
                )));
                send(OPENAI_SSE_DONE.to_string());
                return false;
            }
        };

        for event in parser.push(&read_buf[..n]) {
            match event.event_type.as_str() {
                "reasoningContentEvent" => {
                    let (text, _signature) = extract_reasoning_parts(&event.payload);
                    if text.is_empty() {
                        continue;
                    }
                    // OpenAI 侧思维链用 reasoning_content；仅在首个增量时带 role 之外无需额外信封
                    thinking_started = true;
                    send(openai_sse_data(&openai_chunk(
                        chat_id,
                        response_model,
                        json!({ "reasoning_content": text }),
                        None,
                    )));
                }
                "assistantResponseEvent" => {
                    let Some(raw_chunk) = event.payload.get("content").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if raw_chunk.is_empty() {
                        continue;
                    }
                    let chunk = protocol_guard.push(raw_chunk);
                    if chunk.is_empty() {
                        continue;
                    }
                    full_text.push_str(&chunk);

                    let visible = text_tool_guard.push(&chunk);
                    if visible.is_empty() {
                        continue;
                    }
                    send(openai_sse_data(&openai_chunk(
                        chat_id,
                        response_model,
                        json!({ "content": visible }),
                        None,
                    )));
                    emitted_text = true;
                }
                "toolUseEvent" => {
                    let name = event
                        .payload
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let tool_id = event
                        .payload
                        .get("toolUseId")
                        .or_else(|| event.payload.get("tool_use_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    // 缺 id 调用没法交给客户端执行，只能丢 —— 但整轮可能因此什么都不剩，所以要留痕。
                    if tool_id.is_empty() {
                        note_dropped_tool(&mut dropped_tool, &name, true);
                        continue;
                    }

                    if !tool_blocks.contains_key(&tool_id) {
                        // 名字没在请求里声明：客户端拿不到 schema，同样只能丢。
                        // ⚠️ 只对**新登记的 id** 校验名字：上游后续增量常常只带 id 与 input 分片，
                        // name 为空是正常的，对已登记的 id 再校验会把入参片段全丢掉。
                        if !recovery_spec.declares(&name) {
                            note_dropped_tool(&mut dropped_tool, &name, false);
                            continue;
                        }
                        tool_order.push(tool_id.clone());
                        tool_blocks.insert(tool_id.clone(), OpenAiToolBlock::new(&name));
                        // 第一个工具的出现位置就是它在 tool_calls 里的 index，必须稳定
                        let index = tool_order.len() - 1;
                        send(openai_sse_data(&openai_chunk(
                            chat_id,
                            response_model,
                            json!({
                                "tool_calls": [{
                                    "index": index,
                                    "id": tool_id,
                                    "type": "function",
                                    "function": { "name": name, "arguments": "" },
                                }]
                            }),
                            None,
                        )));
                        emitted_any_tool_call = true;
                    }

                    let index = tool_order
                        .iter()
                        .position(|id| id == &tool_id)
                        .unwrap_or(0);
                    let Some(block) = tool_blocks.get_mut(&tool_id) else {
                        continue;
                    };
                    // 名字中途变化视为上游不稳定：只标记，不中断已发出的增量
                    if !name.is_empty() && block.name != name {
                        block.invalid = true;
                        continue;
                    }
                    // 入参增量照原样外发即可；「本轮是否完整」只有整轮结束才判得出来，
                    // 不在这里用 `stop` 标记（OpenAI 侧无法撤回已发出的 arguments）。
                    match event.payload.get("input") {
                        Some(Value::String(fragment)) if !fragment.is_empty() => {
                            block.arguments.push_str(fragment);
                            send(openai_sse_data(&openai_chunk(
                                chat_id,
                                response_model,
                                json!({
                                    "tool_calls": [{
                                        "index": index,
                                        "function": { "arguments": fragment },
                                    }]
                                }),
                                None,
                            )));
                        }
                        Some(value) if value.is_object() => {
                            // 上游偶发直接给完整对象：转成 JSON 文本一次性发出
                            let text =
                                serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
                            if block.arguments.is_empty() {
                                block.arguments.push_str(&text);
                                send(openai_sse_data(&openai_chunk(
                                    chat_id,
                                    response_model,
                                    json!({
                                        "tool_calls": [{
                                            "index": index,
                                            "function": { "arguments": text },
                                        }]
                                    }),
                                    None,
                                )));
                            }
                        }
                        _ => {}
                    }
                }
                "metadataEvent" => {
                    if let Some(reason) = event.payload.get("stopReason").and_then(|v| v.as_str()) {
                        stop_reason = map_kiro_stop_reason(reason);
                    }
                }
                _ => {}
            }
        }
    }

    let event_stream_clean = parser.finish();
    if !event_stream_clean {
        stop_reason = "max_tokens".to_string();
    }

    // 尾包正文：与 Anthropic 路径一致，先放行协议守护的滞留内容，再结算文本工具恢复
    let trailing_text = protocol_guard.finish();
    if !trailing_text.is_empty() {
        full_text.push_str(&trailing_text);
        let visible = text_tool_guard.push(&trailing_text);
        if !visible.is_empty() {
            send(openai_sse_data(&openai_chunk(
                chat_id,
                response_model,
                json!({ "content": visible }),
                None,
            )));
            emitted_text = true;
        }
    }

    let recovered_finish = text_tool_guard.finish();
    if recovered_finish.incomplete_tool {
        stop_reason = "max_tokens".to_string();
    }

    // 整轮结束后才能判定原生工具是否合法：入参必须是完整 JSON 且通过请求声明的 schema。
    //
    // 空入参视为 `{}`（与 Anthropic 路径 `NativeToolBlock::finish` 一致）：模型对无参工具
    // 常常一个 `input` 分片都不发，只有 name —— 若把「没收到入参」判成残缺，会让这类调用
    // 每次都被回退成错误正文。
    let mut invalid_native_tool = false;
    for tool_id in &tool_order {
        let Some(block) = tool_blocks.get(tool_id) else {
            invalid_native_tool = true;
            continue;
        };
        if block.invalid {
            invalid_native_tool = true;
            continue;
        }
        let trimmed = block.arguments.trim();
        let parsed = if trimmed.is_empty() {
            Some(json!({}))
        } else {
            serde_json::from_str::<Value>(trimmed).ok()
        };
        let valid = parsed
            .as_ref()
            .is_some_and(|input| recovery_spec.validates_input(&block.name, input));
        if !valid {
            invalid_native_tool = true;
        }
    }

    // 文本恢复出的内容：guard 只要见到请求声明了 tools 就会滞留末尾字符，见到
    // `{`/`[`/```/`<invoke` 起更是把后续正文整段缓冲到 finish 才归还 —— Text 必须
    // 补发为正文，否则上游明明说完，客户端却看到回复句中截断。Tool 只有在整轮
    // 没有原生工具时才作为 tool_calls 补发，避免与已发出的增量重复
    // （`is_native_mirror` 判定同一调用）。
    let mut recovered_tool_index = tool_order.len();
    for part in recovered_finish.parts {
        match part {
            RecoveredContent::Text(text) if !text.is_empty() => {
                send(openai_sse_data(&openai_chunk(
                    chat_id,
                    response_model,
                    json!({ "content": text }),
                    None,
                )));
                emitted_text = true;
            }
            RecoveredContent::Tool(tool) => {
                if invalid_native_tool {
                    continue;
                }
                if tool_blocks.values().any(|native| {
                    native.name == tool.get("name").and_then(Value::as_str).unwrap_or("")
                        && serde_json::from_str::<Value>(native.arguments.trim())
                            .ok()
                            .is_some_and(|input| recovery_spec.is_native_mirror(&tool, &json!({ "input": input })))
                }) {
                    continue;
                }
                let Some(call) = anthropic_tool_use_to_openai(&tool, recovered_tool_index) else {
                    continue;
                };
                recovered_tool_index += 1;
                emitted_any_tool_call = true;
                send(openai_sse_data(&openai_chunk(
                    chat_id,
                    response_model,
                    json!({ "tool_calls": [call] }),
                    None,
                )));
            }
            RecoveredContent::Text(_) => {}
        }
    }

    // 非法工具：整轮回退成一条错误正文，避免客户端拿着残缺的 arguments 去执行工具。
    //
    // 但**只在还没有外发过任何 tool_calls 分片时**才回退 finish_reason。原因：
    // OpenAI 客户端是按「收到 tool_calls 分片」来认定这轮是工具调用的，一旦分片
    // 已经发出去，再把 finish_reason 从 `tool_calls` 改成 `stop` 只会自相矛盾 ——
    // 有的 SDK 仍会尝试解析残缺 arguments 并执行，有的则会直接报协议不一致。
    // 已经外发时保留 `tool_calls`，让客户端自己做权威校验（它能看到 schema 与实际入参），
    // 并额外补一条错误正文供上层展示。
    let final_stop = if invalid_native_tool && !emitted_any_tool_call {
        send(openai_sse_data(&openai_chunk(
            chat_id,
            response_model,
            json!({ "content": "API Error: model returned an incomplete tool call" }),
            None,
        )));
        "end_turn"
    } else if invalid_native_tool {
        send(openai_sse_data(&openai_chunk(
            chat_id,
            response_model,
            json!({ "content": "API Error: model returned an incomplete tool call" }),
            None,
        )));
        stop_reason = "tool_use".to_string();
        &stop_reason
    } else if emitted_any_tool_call {
        stop_reason = "tool_use".to_string();
        &stop_reason
    } else if !emitted_text {
        // 一条正文都没发出去。注意判据是「发了什么」而不是「上游说了什么」：
        // 只有思考的回合在这里同样命中 —— 客户端的界面不会把 reasoning 当回答，
        // 静默收尾等于让用户面对一个空白回合。
        let fallback = empty_turn_fallback(
            &stop_reason,
            protocol_guard.detected(),
            thinking_started,
            dropped_tool.as_deref(),
        );
        send(openai_sse_data(&openai_chunk(
            chat_id,
            response_model,
            json!({ "content": fallback }),
            None,
        )));
        &stop_reason
    } else {
        &stop_reason
    };

    let normalized = normalize_stop_reason(final_stop, emitted_any_tool_call, protocol_guard.detected());
    send(openai_sse_data(&openai_chunk(
        chat_id,
        response_model,
        json!({}),
        Some(anthropic_stop_reason_to_openai(normalized)),
    )));
    send(openai_sse_data(&openai_usage_chunk(
        chat_id,
        response_model,
        estimate_tokens(&full_text),
    )));
    send(OPENAI_SSE_DONE.to_string());
    event_stream_clean
}

/// 流式聚合中的单个 OpenAI 工具调用。
struct OpenAiToolBlock {
    name: String,
    /// 累加的 `arguments` JSON 文本（OpenAI 规范是字符串流）
    arguments: String,
    /// 上游中途改过工具名或入参无法解析 —— 整轮结束时据此回退
    invalid: bool,
}

impl OpenAiToolBlock {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            arguments: String::new(),
            invalid: false,
        }
    }
}

/// 把 Kiro 事件流翻译成 Responses SSE（`SseFlavor::Responses` 的出参管道）。
///
/// 与 `pipe_kiro_body_to_openai_sse` 同构：同一套协议守护、文本工具恢复与工具
/// schema 校验，只是出参形状换成 Responses 事件（见 `kiro::responses`）。两处刻意
/// 的差异：思维链走 reasoning item 的 summary 信封（Codex 只认
/// `reasoning_summary_text.*` 这一路）；`emit_reasoning = false`（请求里
/// `reasoning.summary = "none"`）时整轮不发 reasoning item。读流失败发
/// `response.failed` 而不是伪造正文 —— Codex 对失败事件有专门处理，
/// 比假装成功更诚实。同理，上游在事件之间**干净断流**（读到了 EOF、没报错，但整轮
/// 没出现 `metadataEvent`）时按截断收尾：`incomplete_details = max_tokens` + 诊断
/// 日志，不把半截正文伪装成完整回答 —— 正常结束的流必带 metadataEvent（见
/// `eventstream` 测试样本），缺了它就是没说完。
fn pipe_kiro_body_to_responses_sse(
    mut reader: impl Read,
    recovery_spec: ToolRecoverySpec,
    response_id: &str,
    response_model: &str,
    emit_reasoning: bool,
    mut send: impl FnMut(String),
) -> bool {
    let mut emitter = ResponsesEmitter::new(response_id, response_model);
    send(emitter.event_created());
    send(emitter.event_in_progress());

    let mut parser = IncrementalEventStream::new();
    let mut read_buf = [0u8; 8192];
    let mut full_text = String::new();
    let mut stop_reason = "end_turn".to_string();
    let mut saw_metadata = false;
    let mut protocol_guard = ProtocolTextGuard::default();
    let mut text_tool_guard = TextToolRecoveryGuard::new(recovery_spec.clone());

    let mut tool_blocks: HashMap<String, OpenAiToolBlock> = HashMap::new();
    let mut tool_order: Vec<String> = Vec::new();
    let mut emitted_any_tool_call = false;

    loop {
        let n = match reader.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let msg = format!("读取 Kiro 流失败: {e}");
                emitter.close_reasoning(&mut send);
                emitter.close_message(&mut send);
                emitter.close_function_call(&mut send);
                send(emitter.event_failed("upstream_error", &msg));
                return false;
            }
        };

        for event in parser.push(&read_buf[..n]) {
            match event.event_type.as_str() {
                // 思考增量 → reasoning item 的 summary 通道。空正文（只带签名的
                // reasoningContentEvent）不在这里开 item，交给 push_reasoning 忽略。
                "reasoningContentEvent" if emit_reasoning => {
                    // ⚠️ 2026-11-23 实测：上游会把思考改成**加密**下发
                    // （payload 只有 `redactedContent`，约 7KB 密文，没有明文文本）。
                    // 这种事件在 Anthropic 侧对应 `redacted_thinking`，设计上不给用户看，
                    // 所以解析出空文本时这里什么都不发 —— 不是丢数据，是无内容可发。
                    let (text, _signature) = extract_reasoning_parts(&event.payload);
                    emitter.push_reasoning(&mut send, &text);
                }
                "reasoningContentEvent" => {}
                "assistantResponseEvent" => {
                    let Some(raw_chunk) = event.payload.get("content").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if raw_chunk.is_empty() {
                        continue;
                    }
                    let chunk = protocol_guard.push(raw_chunk);
                    if chunk.is_empty() {
                        continue;
                    }
                    full_text.push_str(&chunk);
                    let visible = text_tool_guard.push(&chunk);
                    if visible.is_empty() {
                        continue;
                    }
                    emitter.open_message(&mut send);
                    emitter.push_text(&mut send, &visible);
                }
                "toolUseEvent" => {
                    let tool_id = event
                        .payload
                        .get("toolUseId")
                        .or_else(|| event.payload.get("tool_use_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if tool_id.is_empty() {
                        continue;
                    }
                    let name = event
                        .payload
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    if !tool_blocks.contains_key(&tool_id) {
                        if !recovery_spec.declares(&name) {
                            continue;
                        }
                        tool_order.push(tool_id.clone());
                        tool_blocks.insert(tool_id.clone(), OpenAiToolBlock::new(&name));
                        emitter.open_function_call(&mut send, &tool_id, &name);
                        emitted_any_tool_call = true;
                    }

                    let Some(block) = tool_blocks.get_mut(&tool_id) else {
                        continue;
                    };
                    // 名字中途变化视为上游不稳定：只标记，不中断已发出的增量
                    if !name.is_empty() && block.name != name {
                        block.invalid = true;
                        continue;
                    }
                    match event.payload.get("input") {
                        Some(Value::String(fragment)) if !fragment.is_empty() => {
                            block.arguments.push_str(fragment);
                            emitter.push_function_arguments(&mut send, fragment);
                        }
                        Some(value) if value.is_object() => {
                            // 上游偶发直接给完整对象：转成 JSON 文本一次性发出
                            let text =
                                serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
                            if block.arguments.is_empty() {
                                block.arguments.push_str(&text);
                                emitter.push_function_arguments(&mut send, &text);
                            }
                        }
                        _ => {}
                    }
                }
                "metadataEvent" => {
                    saw_metadata = true;
                    if let Some(reason) = event.payload.get("stopReason").and_then(|v| v.as_str()) {
                        stop_reason = map_kiro_stop_reason(reason);
                    }
                }
                _ => {}
            }
        }
    }

    let event_stream_clean = parser.finish();
    if !event_stream_clean {
        stop_reason = "max_tokens".to_string();
    } else if !saw_metadata {
        // 上游在事件之间干净断流：EOF 没报错，但整轮连 metadataEvent 都没有 ——
        // 正常结束的流必带它（eventstream 测试样本），缺了就是没说完。按截断收尾
        // 并留诊断，不再把半截正文伪装成完整的 end_turn。
        diag_log(&format!(
            "[responses-stream] eof_without_metadata text_len={} tool_calls={}",
            full_text.len(),
            tool_order.len()
        ));
        stop_reason = "max_tokens".to_string();
    }

    // 尾包正文：先放行协议守护的滞留内容，再结算文本工具恢复
    let trailing_text = protocol_guard.finish();
    if !trailing_text.is_empty() {
        full_text.push_str(&trailing_text);
        let visible = text_tool_guard.push(&trailing_text);
        if !visible.is_empty() {
            emitter.open_message(&mut send);
            emitter.push_text(&mut send, &visible);
        }
    }

    let recovered_finish = text_tool_guard.finish();
    if recovered_finish.incomplete_tool {
        stop_reason = "max_tokens".to_string();
    }

    // 整轮结束后才能判定原生工具是否合法（与 chat 管道同一套规则：空入参视为 {}）
    let mut invalid_native_tool = false;
    for tool_id in &tool_order {
        let Some(block) = tool_blocks.get(tool_id) else {
            invalid_native_tool = true;
            continue;
        };
        if block.invalid {
            invalid_native_tool = true;
            continue;
        }
        let trimmed = block.arguments.trim();
        let parsed = if trimmed.is_empty() {
            Some(json!({}))
        } else {
            serde_json::from_str::<Value>(trimmed).ok()
        };
        let valid = parsed
            .as_ref()
            .is_some_and(|input| recovery_spec.validates_input(&block.name, input));
        if !valid {
            invalid_native_tool = true;
        }
    }

    // 文本恢复出的内容：guard 只要见到请求声明了 tools 就会滞留末尾字符，见到
    // `{`/`[`/```/`<invoke` 起更是把后续正文整段缓冲到 finish 才归还 —— Text 必须
    // 补发为正文，否则上游明明说完，客户端却看到回复句中截断（Codex 实测即此）。
    // Tool 仍只在整轮没有非法原生工具时补发（同 chat 的 is_native_mirror 判定）。
    for part in recovered_finish.parts {
        match part {
            RecoveredContent::Text(text) if !text.is_empty() => {
                emitter.open_message(&mut send);
                emitter.push_text(&mut send, &text);
            }
            RecoveredContent::Tool(tool) => {
                if invalid_native_tool {
                    continue;
                }
                if tool_blocks.values().any(|native| {
                    native.name == tool.get("name").and_then(Value::as_str).unwrap_or("")
                        && serde_json::from_str::<Value>(native.arguments.trim())
                            .ok()
                            .is_some_and(|input| recovery_spec.is_native_mirror(&tool, &json!({ "input": input })))
                }) {
                    continue;
                }
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let call_id = tool.get("id").and_then(Value::as_str).unwrap_or("");
                let input = tool.get("input").cloned().unwrap_or_else(|| json!({}));
                let arguments =
                    serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string());
                emitter.open_function_call(&mut send, call_id, name);
                emitter.push_function_arguments(&mut send, &arguments);
                emitter.close_function_call(&mut send);
                emitted_any_tool_call = true;
            }
            RecoveredContent::Text(_) => {}
        }
    }

    // 非法工具：补一条错误正文。与 chat 相同的取舍 —— 增量已外发时保留已发出的
    // items（撤不回），由客户端拿 schema 自行校验。
    if invalid_native_tool {
        emitter.open_message(&mut send);
        emitter.push_text(&mut send, "API Error: model returned an incomplete tool call");
    }

    let final_stop = if invalid_native_tool && !emitted_any_tool_call {
        "end_turn"
    } else if invalid_native_tool {
        stop_reason = "tool_use".to_string();
        &stop_reason
    } else if emitted_any_tool_call {
        stop_reason = "tool_use".to_string();
        &stop_reason
    } else if full_text.is_empty() {
        let fallback = if stop_reason == "tool_use" {
            "API Error: upstream claimed tool_use but returned no tool call"
        } else if protocol_guard.detected() {
            "API Error: response interrupted by protocol leak"
        } else {
            "API Error: empty assistant response"
        };
        emitter.open_message(&mut send);
        emitter.push_text(&mut send, fallback);
        &stop_reason
    } else {
        &stop_reason
    };

    let normalized =
        normalize_stop_reason(final_stop, emitted_any_tool_call, protocol_guard.detected());
    emitter.close_reasoning(&mut send);
    emitter.close_function_call(&mut send);
    emitter.close_message(&mut send);
    let incomplete = (normalized == "max_tokens").then_some("max_tokens");
    send(emitter.event_completed(
        responses_usage(estimate_tokens(&full_text)),
        incomplete,
    ));
    event_stream_clean
}

/// 先立刻打开 SSE，再请求 Kiro；避免等上游整包结束后才开始响应。
fn respond_sse_stream_fetch(
    request: Request,
    message_id: String,
    response_model: String,
    plan: RequestPlan,
    initial: PreparedAttempt,
    recovery_spec: ToolRecoverySpec,
    health: Arc<ProxyHealth>,
    entry: Option<Arc<DedupEntry>>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    // 只有真正会打 GenerateAssistantResponse 的 leader 才占用上游并发许可。
    let Some(permit) = try_acquire_request(&active_requests, MAX_CONCURRENT_REQUESTS) else {
        if let Some(entry) = &entry {
            dedup.mark_failed(entry);
        }
        return error_response(
            request,
            429,
            "Too many concurrent requests.",
            "rate_limit_error",
        );
    };

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
    // reader Drop 只停止下游写入；producer 仍完整消费上游并填满 dedup buffer。
    let client_gone = Arc::new(AtomicBool::new(false));
    // 心跳：producer 阻塞等 Kiro 首字节 / 事件间隙期间持续发 SSE 注释，防止连接空转被掐。
    let hb_tx = tx.clone();
    let hb_gone = Arc::clone(&client_gone);
    thread::spawn(move || {
        while !hb_gone.load(Ordering::Relaxed) {
            thread::sleep(SSE_HEARTBEAT_INTERVAL);
            if hb_gone.load(Ordering::Relaxed) {
                break;
            }
            // try_send：通道满（说明数据在流动）时跳过，绝不阻塞心跳
            let _ = hb_tx.try_send(b": keepalive\n\n".to_vec());
        }
    });

    let eof_tx = tx.clone();
    let producer_gone = Arc::clone(&client_gone);
    let producer = thread::spawn(move || {
        let _permit = permit;
        // 即使客户端已断开也继续 append 完整缓冲；仅跳过对已关闭 tx 的写入。
        let mut send = |chunk: String| {
            if let Some(entry) = &entry {
                dedup.append(entry, chunk.as_bytes());
            }
            if !producer_gone.load(Ordering::Acquire)
                && tx.send(chunk.into_bytes()).is_err()
            {
                producer_gone.store(true, Ordering::Release);
            }
        };

        let message_start = sse_event(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": response_model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 0, "output_tokens": 0 },
                }
            }),
        );

        // 首字节前透明重试：拿到上游首个数据块之前不发 message_start，
        // 建连/首读失败可整体重做，客户端无感；空窗期由心跳线程的 SSE 注释顶住。
        // 若上游判定当前账号积分用尽，也在首帧前换到下一个账号重建请求重试。
        let mut tried: Vec<String> = Vec::new();
        let mut current = initial;
        let reader: Box<dyn Read> = loop {
            let responses_channel = current.responses_channel;
            let runtime_url = plan.runtime_url.clone();
            let upstream_url = if responses_channel {
                super::upstream_responses::responses_endpoint(&runtime_url)
            } else {
                runtime_url.clone()
            };
            let body_log = truncate_for_log(
                &serde_json::to_string(&current.built).unwrap_or_default(),
                2048,
            );
            let result = {
                let auth = current.auth.as_ref();
                let built = &current.built;
                kiro_post_seeded_with("[stream]", &body_log, || {
                    if responses_channel {
                        super::upstream_responses::responses_post(
                            &auth.runtime,
                            auth,
                            &upstream_url,
                            built,
                        )
                    } else {
                        kiro_post(
                            &auth.runtime,
                            auth,
                            &runtime_url,
                            "KiroRuntimeService.GenerateAssistantResponse",
                            built,
                        )
                    }
                })
            };
            match result {
                Ok(SeededUpstream::Seeded(body)) => {
                    break if responses_channel {
                        // 新通道的流是 Responses SSE：先适配成内部 Event Stream，
                        // 既有出参管道（Anthropic SSE 翻译）零改动接手。
                        Box::new(super::upstream_responses::ResponsesEventAdapter::new(body))
                            as Box<dyn Read>
                    } else {
                        Box::new(body) as Box<dyn Read>
                    };
                }
                Ok(SeededUpstream::Empty(response)) => break Box::new(response) as Box<dyn Read>,
                Ok(SeededUpstream::Status(response)) => {
                    let status = response.status();
                    let bytes = response.bytes().unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    if routing::is_quota_exhausted(status.as_u16(), &text) {
                        health.record_failure();
                        let message = upstream_error_message(&text);
                        diag_log(&format!(
                            "[stream] account={} quota_exhausted status={status} resp={message}",
                            current.account_id
                        ));
                        match plan.failover(&current.account_id, &mut tried) {
                            Ok(next) => {
                                current = next;
                                continue;
                            }
                            Err(FailoverError::NoAccount(message))
                            | Err(FailoverError::Prepare(message)) => {
                                send(message_start.clone());
                                finish_sse_after_error(&mut send, &message);
                                if let Some(entry) = &entry {
                                    dedup.mark_failed(entry);
                                }
                                let _ = eof_tx.send(Vec::new());
                                return;
                            }
                        }
                    }
                    health.record_failure();
                    diag_log(&format!(
                        "[stream] status={status} body={} resp={text}",
                        body_log
                    ));
                    let message = upstream_error_message(&text);
                    send(message_start.clone());
                    finish_sse_after_error(&mut send, &message);
                    if let Some(entry) = &entry {
                        dedup.mark_failed(entry);
                    }
                    let _ = eof_tx.send(Vec::new());
                    return;
                }
                Err(e) => {
                    health.record_failure();
                    // 重试耗尽：首帧仍未发出，先补 message_start 再按原样收尾。
                    send(message_start.clone());
                    finish_sse_after_error(&mut send, &e);
                    if let Some(entry) = &entry {
                        dedup.mark_failed(entry);
                    }
                    let _ = eof_tx.send(Vec::new());
                    return;
                }
            }
        };

        // 上游已提交：此刻发首帧。
        send(message_start);
        // 立即刷出首包，避免客户端一直空等
        send(": keepalive\n\n".to_string());

        // 声明了工具也必须边收边推：早期版本把带 tools 的请求整条 `read_to_end`
        // 之后再吐，用户看到的是「等半天，然后整段答案一次性出现」——
        // 也就是常被误判成「这个模型不支持流式」的现象。工具块的整轮校验本来
        // 就只影响块内入参，正文没有理由陪着一起等。
        let clean = pipe_kiro_body_to_anthropic_sse(reader, recovery_spec, send);
        if clean {
            health.record_success();
            if let Some(e) = &entry {
                dedup.mark_completed(e);
            }
        } else {
            health.record_failure();
            if let Some(e) = &entry {
                dedup.mark_failed(e);
            }
        }
        let _ = eof_tx.send(Vec::new());
    });

    let reader = ChannelReader {
        rx,
        current: Vec::new(),
        pos: 0,
        eof: false,
        client_gone: Some(Arc::clone(&client_gone)),
    };
    let mut headers = vec![
        Header::from_bytes("Content-Type", "text/event-stream; charset=utf-8").unwrap(),
        Header::from_bytes("Cache-Control", "no-cache").unwrap(),
        Header::from_bytes("Connection", "keep-alive").unwrap(),
        Header::from_bytes("X-Accel-Buffering", "no").unwrap(),
    ];
    headers.extend(cors_headers_for(&request));
    let response = Response::new(StatusCode(200), headers, reader, None, None)
        .with_chunked_threshold(0);

    let _ = request.respond(response);
    // 有界等待 producer：客户端断开后（client_gone 已置位）最多再等一小段让线程收尾，
    // 避免 handler 线程被最长 1500s 的上游请求永久卡住（旧实现直接 join）。
    let join_deadline = Instant::now() + Duration::from_millis(500);
    while !producer.is_finished() && Instant::now() < join_deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

/// OpenAI 兼容的流式响应：先开 SSE 头，再请求 Kiro，逐块推 `chat.completion.chunk`。
///
/// 与 Anthropic 版本的骨架完全一致（并发许可 → 心跳 → producer/reader → 有界 join），
/// 只有三处不同：
/// - 首包是 `role` chunk 而非 `message_start`，且帧格式为纯 `data:`（无 `event:` 行）；
/// - 正文解析走 `pipe_kiro_body_to_openai_sse`，产出 OpenAI delta；
/// - 以 `data: [DONE]` 收尾，而非 `message_stop` 事件。
///
/// 缓冲区语义与 Anthropic 路径共享：producer 即使在下游断开后也继续填满 dedup buffer，
/// 因此 follower 能重放到完整流。**但要注意 dedup buffer 里存的是 OpenAI 形状的字节**，
/// 而 OpenAI 与 Anthropic 请求归一化后指纹相同 —— 若两者混用同一 body，
/// follower 会拿到形状不匹配的缓冲。为此 `DedupStore::fingerprint` 的输入已包含协议标识
/// （见该函数实现），保证两套协议互不串流。
#[allow(clippy::too_many_arguments)]
/// 流式管道的协议口味。两条路径共用心跳、并发许可、去重与通道Reader等全部
/// 流式基础设施，差异只有三处：首帧、出参管道、失败收尾。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SseFlavor {
    /// OpenAI Chat Completions（`chat.completion.chunk` + `data: [DONE]`）。
    Chat,
    /// OpenAI Responses API（带 type 的事件对象，无 `[DONE]`，见 `kiro::responses`）。
    /// `emit_reasoning` 由请求的 `reasoning.summary` 决定（`"none"` 才是关）。
    Responses { emit_reasoning: bool },
}

fn respond_openai_sse_stream_fetch(
    request: Request,
    chat_id: String,
    response_model: String,
    flavor: SseFlavor,
    plan: RequestPlan,
    initial: PreparedAttempt,
    recovery_spec: ToolRecoverySpec,
    health: Arc<ProxyHealth>,
    entry: Option<Arc<DedupEntry>>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    let Some(permit) = try_acquire_request(&active_requests, MAX_CONCURRENT_REQUESTS) else {
        if let Some(entry) = &entry {
            dedup.mark_failed(entry);
        }
        return openai_error_response(
            request,
            429,
            "Too many concurrent requests.",
            "rate_limit_error",
        );
    };

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
    let client_gone = Arc::new(AtomicBool::new(false));
    let hb_tx = tx.clone();
    let hb_gone = Arc::clone(&client_gone);
    thread::spawn(move || {
        while !hb_gone.load(Ordering::Relaxed) {
            thread::sleep(SSE_HEARTBEAT_INTERVAL);
            if hb_gone.load(Ordering::Relaxed) {
                break;
            }
            // SSE 注释行；OpenAI 客户端同样必须忽略，可安全复用同一心跳机制
            let _ = hb_tx.try_send(b": keepalive\n\n".to_vec());
        }
    });

    let eof_tx = tx.clone();
    let producer_gone = Arc::clone(&client_gone);
    let producer = thread::spawn(move || {
        let _permit = permit;
        let mut send = |chunk: String| {
            if let Some(entry) = &entry {
                dedup.append(entry, chunk.as_bytes());
            }
            if !producer_gone.load(Ordering::Acquire) && tx.send(chunk.into_bytes()).is_err() {
                producer_gone.store(true, Ordering::Release);
            }
        };

        // Responses 的首帧（response.created / in_progress）由出参管道自己发；
        // chat 的首帧是 role 声明 chunk。两者都推迟到上游提交后发出，
        // 建连/首读失败时整体重做，客户端无感（见 kiro_post_seeded_with）。
        // 上游判定当前账号积分用尽时，同样在首帧前换号重建请求重试。
        let mut tried: Vec<String> = Vec::new();
        let mut current = initial;
        let reader: Box<dyn Read> = loop {
            let responses_channel = current.responses_channel;
            let runtime_url = plan.runtime_url.clone();
            let upstream_url = if responses_channel {
                super::upstream_responses::responses_endpoint(&runtime_url)
            } else {
                runtime_url.clone()
            };
            let body_log = truncate_for_log(
                &serde_json::to_string(&current.built).unwrap_or_default(),
                2048,
            );
            let result = {
                let auth = current.auth.as_ref();
                let built = &current.built;
                kiro_post_seeded_with("[openai-stream]", &body_log, || {
                    if responses_channel {
                        super::upstream_responses::responses_post(
                            &auth.runtime,
                            auth,
                            &upstream_url,
                            built,
                        )
                    } else {
                        kiro_post(
                            &auth.runtime,
                            auth,
                            &runtime_url,
                            "KiroRuntimeService.GenerateAssistantResponse",
                            built,
                        )
                    }
                })
            };
            match result {
                Ok(SeededUpstream::Seeded(body)) => {
                    break if responses_channel {
                        // 新通道的流是 Responses SSE：先适配成内部 Event Stream，
                        // 既有出参管道（OpenAI / Responses 翻译）零改动接手。
                        Box::new(super::upstream_responses::ResponsesEventAdapter::new(body))
                            as Box<dyn Read>
                    } else {
                        Box::new(body) as Box<dyn Read>
                    };
                }
                Ok(SeededUpstream::Empty(response)) => break Box::new(response) as Box<dyn Read>,
                Ok(SeededUpstream::Status(response)) => {
                    let status = response.status();
                    let bytes = response.bytes().unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    if routing::is_quota_exhausted(status.as_u16(), &text) {
                        health.record_failure();
                        let message = upstream_error_message(&text);
                        diag_log(&format!(
                            "[openai-stream] account={} quota_exhausted status={status} resp={message}",
                            current.account_id
                        ));
                        match plan.failover(&current.account_id, &mut tried) {
                            Ok(next) => {
                                current = next;
                                continue;
                            }
                            Err(FailoverError::NoAccount(message))
                            | Err(FailoverError::Prepare(message)) => {
                                if flavor == SseFlavor::Chat {
                                    send(openai_sse_data(&openai_role_chunk(
                                        &chat_id,
                                        &response_model,
                                    )));
                                }
                                match flavor {
                                    SseFlavor::Chat => finish_openai_sse_after_error(
                                        &mut send,
                                        &chat_id,
                                        &response_model,
                                        &message,
                                    ),
                                    SseFlavor::Responses { .. } => finish_responses_after_error(
                                        &mut send,
                                        &chat_id,
                                        &response_model,
                                        &message,
                                    ),
                                }
                                if let Some(entry) = &entry {
                                    dedup.mark_failed(entry);
                                }
                                let _ = eof_tx.send(Vec::new());
                                return;
                            }
                        }
                    }
                    health.record_failure();
                    // 新通道 4xx/5xx 时打请求体结构画像：body_log 只有前 2048 字符，
                    // 分不清「结构性问题 vs 超大请求体」，画像行补上这个盲区
                    // （2026-12-08 Codex 长会话 400 request_body_invalid 事故的定位教训）。
                    if responses_channel && status.as_u16() >= 400 {
                        diag_log(&format!(
                            "[openai-stream] upstream_profile status={status} {}",
                            super::upstream_responses::body_profile(&current.built)
                        ));
                    }
                    diag_log(&format!(
                        "[openai-stream] status={status} body={} resp={text}",
                        body_log
                    ));
                    let message = upstream_error_message(&text);
                    if flavor == SseFlavor::Chat {
                        send(openai_sse_data(&openai_role_chunk(&chat_id, &response_model)));
                    }
                    match flavor {
                        SseFlavor::Chat => finish_openai_sse_after_error(
                            &mut send,
                            &chat_id,
                            &response_model,
                            &message,
                        ),
                        SseFlavor::Responses { .. } => finish_responses_after_error(
                            &mut send,
                            &chat_id,
                            &response_model,
                            &message,
                        ),
                    }
                    if let Some(entry) = &entry {
                        dedup.mark_failed(entry);
                    }
                    let _ = eof_tx.send(Vec::new());
                    return;
                }
                Err(e) => {
                    health.record_failure();
                    // 重试耗尽：首帧尚未发出，先补首帧再按原样收尾。
                    if flavor == SseFlavor::Chat {
                        send(openai_sse_data(&openai_role_chunk(&chat_id, &response_model)));
                    }
                    match flavor {
                        SseFlavor::Chat => finish_openai_sse_after_error(
                            &mut send,
                            &chat_id,
                            &response_model,
                            &e,
                        ),
                        SseFlavor::Responses { .. } => finish_responses_after_error(
                            &mut send,
                            &chat_id,
                            &response_model,
                            &e,
                        ),
                    }
                    if let Some(entry) = &entry {
                        dedup.mark_failed(entry);
                    }
                    let _ = eof_tx.send(Vec::new());
                    return;
                }
            }
        };

        if flavor == SseFlavor::Chat {
            send(openai_sse_data(&openai_role_chunk(&chat_id, &response_model)));
        }
        send(": keepalive\n\n".to_string());

        let clean = match flavor {
            SseFlavor::Chat => pipe_kiro_body_to_openai_sse(
                reader,
                recovery_spec,
                &chat_id,
                &response_model,
                send,
            ),
            SseFlavor::Responses { emit_reasoning } => pipe_kiro_body_to_responses_sse(
                reader,
                recovery_spec,
                &chat_id,
                &response_model,
                emit_reasoning,
                send,
            ),
        };
        if clean {
            health.record_success();
            if let Some(e) = &entry {
                dedup.mark_completed(e);
            }
        } else {
            health.record_failure();
            if let Some(e) = &entry {
                dedup.mark_failed(e);
            }
        }
        let _ = eof_tx.send(Vec::new());
    });

    let reader = ChannelReader {
        rx,
        current: Vec::new(),
        pos: 0,
        eof: false,
        client_gone: Some(Arc::clone(&client_gone)),
    };
    let mut headers = vec![
        Header::from_bytes("Content-Type", "text/event-stream; charset=utf-8").unwrap(),
        Header::from_bytes("Cache-Control", "no-cache").unwrap(),
        Header::from_bytes("Connection", "keep-alive").unwrap(),
        Header::from_bytes("X-Accel-Buffering", "no").unwrap(),
    ];
    headers.extend(cors_headers_for(&request));
    let response = Response::new(StatusCode(200), headers, reader, None, None)
        .with_chunked_threshold(0);

    let _ = request.respond(response);
    let join_deadline = Instant::now() + Duration::from_millis(500);
    while !producer.is_finished() && Instant::now() < join_deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

/// 流式路径的失败收尾：把错误表示成一段 assistant 正文再正常结束。
///
/// 不直接发 error chunk —— 很多 OpenAI SDK 在收到 HTTP 200 之后遇到 error 对象会抛
/// 「unexpected response object」，反而丢掉已收到的正文。与 Anthropic 侧
/// `finish_sse_after_error` 的设计取舍一致。
fn finish_openai_sse_after_error(
    mut send: impl FnMut(String),
    chat_id: &str,
    response_model: &str,
    message: &str,
) {
    let text = if message.trim().is_empty() {
        "API Error: upstream request failed".to_string()
    } else if message.trim().starts_with("API Error:") {
        message.trim().to_string()
    } else {
        format!("API Error: {message}")
    };
    send(openai_sse_data(&openai_chunk(
        chat_id,
        response_model,
        json!({ "content": text }),
        None,
    )));
    send(openai_sse_data(&openai_chunk(
        chat_id,
        response_model,
        json!({}),
        Some("stop"),
    )));
    send(
        openai_sse_data(&openai_usage_chunk(
            chat_id,
            response_model,
            estimate_tokens(&text),
        )),
    );
    send(OPENAI_SSE_DONE.to_string());
}

/// 把已缓冲的完整 SSE 流原样回放给客户端（同 body 请求的复用路径，不产生新的 Kiro 生成）。
fn respond_replayed_sse(request: Request, bytes: Vec<u8>) {
    let mut headers = vec![
        Header::from_bytes("Content-Type", "text/event-stream; charset=utf-8").unwrap(),
        Header::from_bytes("Cache-Control", "no-cache").unwrap(),
        Header::from_bytes("Connection", "keep-alive").unwrap(),
        Header::from_bytes("X-Accel-Buffering", "no").unwrap(),
    ];
    headers.extend(cors_headers_for(&request));
    let response = Response::new(StatusCode(200), headers, Cursor::new(bytes), None, None);
    let _ = request.respond(response);
}

// ============ Kiro 上游调用 ============

/// 从上游错误体提取人话：兼容老协议（`message` / `reason`）与新通道
/// （`error.message`，Responses 风格）。两种协议共用同一收尾逻辑。
fn upstream_error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|error| error.get("message"))
                .filter(|m| !m.is_null())
                .or_else(|| v.get("message"))
                .or_else(|| v.get("reason"))
                .and_then(Value::as_str)
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| text.to_string())
}

fn build_kiro_headers(auth: &Auth, target: &str) -> Result<reqwest::header::HeaderMap, String> {    let authorization = auth
        .get_authorization()?
        .ok_or_else(|| "Missing Kiro credentials. Sign in to Kiro IDE first.".to_string())?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in [
        ("authorization", authorization.as_str()),
        ("tokentype", "SSO_OIDC"),
        ("content-type", "application/x-amz-json-1.0"),
        ("x-amz-target", target),
        ("user-agent", "KiroIDE"),
    ] {
        headers.insert(name, value.parse().map_err(|e| format!("Invalid header {name}: {e}"))?);
    }
    Ok(headers)
}

fn kiro_post(
    client: &Client,
    auth: &Auth,
    url: &str,
    target: &str,
    body: &Value,
) -> Result<ReqwestResponse, String> {
    let do_post = || {
        let headers = build_kiro_headers(auth, target)?;
        client
            .post(url)
            .headers(headers)
            .json(body)
            .send()
            .map_err(|e| format!("Kiro request failed: {e}"))
    };
    let mut response = do_post()?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        // 云池账号先用出 401：先上报「这条云端令牌不可用」，再尝试本机续签（主设备）
        auth.report_upstream_auth_failure(status);
        if auth.refresh_after_auth_failure()? {
            response = do_post()?;
            auth.report_upstream_auth_failure(response.status());
        }
    }
    Ok(response)
}

/// 构造发往上游的请求体：Claude 系走新通道（Responses 形状，见 upstream_responses），
/// 其余模型走老协议 GenerateAssistantResponse。三个入口（Anthropic / OpenAI Chat /
/// OpenAI Responses）共用，入参都是归一化后的 Anthropic 形状。
fn build_outbound_request(
    body: &Value,
    kiro_model: &str,
    profile_arn: Option<&str>,
    model_schema: Option<&Value>,
) -> Result<Value, String> {
    if super::upstream_responses::uses_responses_channel(kiro_model) {
        return super::upstream_responses::build_responses_request(body, kiro_model, profile_arn);
    }
    match model_schema {
        Some(schema) => build_kiro_request_with_schema(body, kiro_model, profile_arn, schema),
        None => build_kiro_request(body, kiro_model, profile_arn),
    }
}

#[cfg(test)]
fn call_kiro_generate(
    client: &Client,
    auth: &Auth,
    config: &ProxyConfig,
    body: &Value,
) -> Result<Vec<KiroEvent>, String> {
    let responses_channel = super::upstream_responses::uses_responses_channel(
        body.get("model").and_then(Value::as_str).unwrap_or(""),
    );
    call_kiro_generate_classified(client, auth, config, body, responses_channel).map_err(|failure| {
        match failure {
            GenerateFailure::Quota(message) | GenerateFailure::Other(message) => message,
        }
    })
}

/// 生成阶段的失败：`Quota` 表示上游判定该账号积分/额度不足，
/// 调用方应把账号标耗尽并在同会话内强制换号重试；`Other` 是普通失败。
enum GenerateFailure {
    Quota(String),
    Other(String),
}

fn call_kiro_generate_classified(
    client: &Client,
    auth: &Auth,
    config: &ProxyConfig,
    body: &Value,
    responses_channel: bool,
) -> Result<Vec<KiroEvent>, GenerateFailure> {
    // Claude 系走新出站通道：不同端点、不同头、不同流格式，收集器之后共用。
    if responses_channel {
        let url = super::upstream_responses::responses_endpoint(&config.runtime_url);
        let response = super::upstream_responses::responses_post(client, auth, &url, body)
            .map_err(|message| {
                if routing::is_quota_exhausted(0, &message) {
                    GenerateFailure::Quota(message)
                } else {
                    GenerateFailure::Other(message)
                }
            })?;
        // 与流式路径同款：新通道非 2xx 时打请求体结构画像（400 定位盲区补齐）
        let status = response.status();
        if status.as_u16() >= 400 {
            diag_log(&format!(
                "[responses] upstream_profile status={status} {}",
                super::upstream_responses::body_profile(body)
            ));
        }
        if !status.is_success() {
            let bytes = response
                .bytes()
                .map_err(|e| GenerateFailure::Other(e.to_string()))?
                .to_vec();
            let text = String::from_utf8_lossy(&bytes).to_string();
            let message = upstream_error_message(&text);
            return Err(if routing::is_quota_exhausted(status.as_u16(), &text) {
                GenerateFailure::Quota(message)
            } else {
                GenerateFailure::Other(message)
            });
        }
        return super::upstream_responses::collect_responses_events(response).map_err(|message| {
            if routing::is_quota_exhausted(0, &message) {
                GenerateFailure::Quota(message)
            } else {
                GenerateFailure::Other(message)
            }
        });
    }
    let response = kiro_post(
        client,
        auth,
        &config.runtime_url,
        "KiroRuntimeService.GenerateAssistantResponse",
        body,
    )
    .map_err(|message| {
        if routing::is_quota_exhausted(0, &message) {
            GenerateFailure::Quota(message)
        } else {
            GenerateFailure::Other(message)
        }
    })?;
    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|e| GenerateFailure::Other(e.to_string()))?
        .to_vec();
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes).to_string();
        diag_log(&format!(
            "[GenerateAssistantResponse] status={status} body={} resp={text}",
            truncate_for_log(&serde_json::to_string(body).unwrap_or_default(), 2048)
        ));
        let message = upstream_error_message(&text);
        return Err(if routing::is_quota_exhausted(status.as_u16(), &text) {
            GenerateFailure::Quota(message)
        } else {
            GenerateFailure::Other(message)
        });
    }
    parse_event_stream_checked(&bytes).map_err(|message| {
        if routing::is_quota_exhausted(0, &message) {
            GenerateFailure::Quota(message)
        } else {
            GenerateFailure::Other(message)
        }
    })
}

/// 准备单次请求失败的原因（用于映射到对应的 HTTP 错误码）。
enum PrepFailure {
    /// 请求侧问题：模型不可用 / 请求体构造失败 → 400。
    Client(String),
    /// 上游控制面问题：profile ARN 解析失败 → 502。
    Upstream(String),
    /// 没有可路由的可用账号（全部积分用尽 / 无凭据）→ 429。
    Unavailable(String),
}

/// 同会话强制换号失败。
enum FailoverError {
    NoAccount(String),
    Prepare(String),
}

/// 某个账号上准备好的出站请求。
struct PreparedAttempt {
    account_id: String,
    auth: Arc<Auth>,
    kiro_model: String,
    built: Value,
    responses_channel: bool,
}

/// 一次生成请求的上下文：路由策略 + 归一化后的请求体。
///
/// 失败换号时必须能**重新按新账号构建请求**：不同账号的 profileArn、模型清单、
/// schema 可能不同，不能拿旧账号的出站包直接重发。
#[derive(Clone)]
struct RequestPlan {
    router: Arc<AccountRouter>,
    session_key: String,
    body: Value,
    requested_model: String,
    default_model: String,
    runtime_url: String,
}

impl RequestPlan {
    fn new(
        router: Arc<AccountRouter>,
        session_key: String,
        body: Value,
        requested_model: String,
        config: &ProxyConfig,
    ) -> Self {
        Self {
            router,
            session_key,
            body,
            requested_model,
            default_model: config.default_model.clone(),
            runtime_url: config.runtime_url.clone(),
        }
    }

    fn prepare(&self, routed: RoutedAccount) -> Result<PreparedAttempt, PrepFailure> {
        let RoutedAccount { id: account_id, auth } = routed;
        let kiro_model = resolve_kiro_model(&auth, &self.requested_model, &self.default_model)
            .map_err(PrepFailure::Client)?;
        let profile_arn = resolve_profile_arn(&auth).map_err(PrepFailure::Upstream)?;
        let model_schema = auth.model_schema(&kiro_model);
        let built = build_outbound_request(
            &self.body,
            &kiro_model,
            profile_arn.as_deref(),
            model_schema.as_ref(),
        )
        .map_err(PrepFailure::Client)?;
        // 为某账号准备好出站请求即视为「本次真正用了这个账号」：记一条最近请求日志。
        crate::request_log::record(
            &account_id,
            &auth.sso_cache_dir,
            &kiro_model_to_public_model_id(&kiro_model),
        );
        Ok(PreparedAttempt {
            account_id,
            responses_channel: super::upstream_responses::uses_responses_channel(&kiro_model),
            auth,
            kiro_model,
            built,
        })
    }

    /// 正常选号并准备请求。`health` 非空时，在选号后、构建前做重试风暴自检。
    fn start(&self, health: Option<&ProxyHealth>) -> Result<PreparedAttempt, PrepFailure> {
        let routed = self
            .router
            .route_request(&self.session_key)
            .map_err(PrepFailure::Unavailable)?;
        if let Some(health) = health {
            if health.needs_preflight() {
                health.run_preflight_recovery(&routed.auth);
            }
        }
        self.prepare(routed)
    }

    /// 当前账号积分用尽：标记耗尽，在同会话内换到下一个可用账号并重建请求。
    fn failover(
        &self,
        failed_id: &str,
        tried: &mut Vec<String>,
    ) -> Result<PreparedAttempt, FailoverError> {
        let routed = self
            .router
            .failover(&self.session_key, failed_id, tried)
            .map_err(FailoverError::NoAccount)?;
        self.prepare(routed).map_err(|failure| match failure {
            PrepFailure::Client(message)
            | PrepFailure::Upstream(message)
            | PrepFailure::Unavailable(message) => FailoverError::Prepare(message),
        })
    }
}

/// 非流式生成：当前账号积分用尽时标记耗尽，并在同会话内换到下一个积分最多的
/// 账号重建请求重试。错误按 (HTTP 状态, OpenAI 错误类型, 文案) 返回，三条协议
/// 各自包装成自己的错误形状。
fn generate_with_failover(
    plan: &RequestPlan,
    initial: PreparedAttempt,
    config: &ProxyConfig,
    health: &ProxyHealth,
    tag: &str,
) -> Result<Vec<KiroEvent>, (u16, &'static str, String)> {
    let mut tried: Vec<String> = Vec::new();
    let mut current = initial;
    loop {
        match call_kiro_generate_classified(
            &current.auth.runtime,
            current.auth.as_ref(),
            config,
            &current.built,
            current.responses_channel,
        ) {
            Ok(events) => return Ok(events),
            Err(GenerateFailure::Quota(message)) => {
                health.record_failure();
                diag_log(&format!(
                    "{tag} account={} quota_exhausted error={message}",
                    current.account_id
                ));
                match plan.failover(&current.account_id, &mut tried) {
                    Ok(next) => current = next,
                    Err(FailoverError::NoAccount(message)) => {
                        return Err((429, "rate_limit_error", message));
                    }
                    Err(FailoverError::Prepare(message)) => {
                        return Err((502, "api_error", message));
                    }
                }
            }
            Err(GenerateFailure::Other(e)) => {
                health.record_failure();
                diag_log(&format!(
                    "{tag} generate_error={e} status=502 body={}",
                    truncate_for_log(
                        &serde_json::to_string(&current.built).unwrap_or_default(),
                        2048
                    )
                ));
                return Err((502, "api_error", e));
            }
        }
    }
}

/// 已预读首个数据块的上游 body：先吐出预读块，再透传剩余内容，
/// 让既有 pipe 函数无感知地接手「重试已提交」的流。
struct SeededKiroBody {
    first: Vec<u8>,
    pos: usize,
    inner: ReqwestResponse,
}

impl Read for SeededKiroBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.first.len() {
            let n = std::cmp::min(buf.len(), self.first.len() - self.pos);
            buf[..n].copy_from_slice(&self.first[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

/// 上游提交结果：首个数据块落地（或确认空流/拿到状态码）之前，首帧不允许外发。
enum SeededUpstream {
    /// 2xx 且已读到首个数据块。
    Seeded(SeededKiroBody),
    /// 2xx 但首读即 EOF：空流，没有可重试的数据，按原空流逻辑收尾。
    Empty(ReqwestResponse),
    /// 非 2xx：语义化失败不重试，交调用方读错误体按原逻辑收尾。
    Status(ReqwestResponse),
}

/// 带「首字节前透明重试」的流式上游请求：建连失败与首读失败时重做整个请求
/// （首帧未发、dedup 缓冲为空，客户端无感）。非 2xx 不重试；重试耗尽返回
/// 最后一次的错误。每次失败的尝试都写诊断日志，便于定位上游断流的真实原因。
/// 请求怎么发由调用方闭包决定（老协议 / 新 Responses 通道共用）。

/// `kiro_post_seeded` 的可注入版本：请求怎么发由调用方决定，便于测试。
fn kiro_post_seeded_with(
    tag: &str,
    body_log: &str,
    mut send_request: impl FnMut() -> Result<ReqwestResponse, String>,
) -> Result<SeededUpstream, String> {
    let mut last_err = String::new();
    for attempt in 1..=UPSTREAM_FIRST_BYTE_ATTEMPTS {
        if attempt > 1 {
            thread::sleep(UPSTREAM_FIRST_BYTE_BACKOFF);
        }
        let response = match send_request() {
            Ok(response) => response,
            Err(e) => {
                diag_log(&format!(
                    "{tag} first_byte_retry attempt={attempt} error={e} body={body_log}"
                ));
                last_err = e;
                continue;
            }
        };
        if !response.status().is_success() {
            return Ok(SeededUpstream::Status(response));
        }
        let mut response = response;
        let mut buf = [0u8; 8192];
        match response.read(&mut buf) {
            Ok(0) => return Ok(SeededUpstream::Empty(response)),
            Ok(n) => {
                return Ok(SeededUpstream::Seeded(SeededKiroBody {
                    first: buf[..n].to_vec(),
                    pos: 0,
                    inner: response,
                }));
            }
            Err(e) => {
                let msg = e.to_string();
                diag_log(&format!(
                    "{tag} first_byte_retry attempt={attempt} error={msg} body={body_log}"
                ));
                last_err = msg;
            }
        }
    }
    Err(last_err)
}

fn resolve_profile_arn(auth: &Auth) -> Result<Option<String>, String> {
    if let Some(arn) = auth.get_sso_profile_arn() {
        return Ok(Some(arn));
    }
    auth.discover_profile_arn()
}

/// 解析出最终发往 Kiro 的模型 ID。
///
/// **不做任何降级**：请求的模型不在账户可用清单里时直接返回错误，由调用方回 400。
///
/// 曾经的做法是「换成账户默认模型」把请求救回来（曾经还配了 `X-Kiro-Actual-Model`
/// 响应头与 `[model-downgrade]` 日志来解释），但那仍然是**静默降级**：请求成功、
/// 答案看起来正常，实际花的可能是另一个模型（甚至另一个族）的额度，倍率能差几倍，
/// 客户端不看响应头就永远发现不了。2026-11-20 按用户要求移除，改为明确报错。
///
/// 清单拿不到（网络/权限问题）时无法判断，按请求原样透传 —— 这不是替换，
/// 上游若真不认这个模型会自己报 `INVALID_MODEL_ID`。
fn resolve_kiro_model(auth: &Auth, requested: &str, default_model: &str) -> Result<String, String> {
    let specified = !requested.trim().is_empty();
    let base = normalize_kiro_model(if specified { Some(requested) } else { None }, default_model);
    // Claude 系走新出站通道（见 upstream_responses）：账户清单已被上游撤掉 Claude，
    // 清单校验对它们不再适用 —— 放行原模型，由新通道显式裁决，绝不替换。
    if super::upstream_responses::uses_responses_channel(&base) {
        return Ok(base);
    }
    let available = match auth.list_available_models() {
        Ok(models) if !models.is_empty() => models,
        _ => return Ok(base),
    };
    if available.iter().any(|model| model == &base) {
        return Ok(base);
    }
    decide_against_list(base, requested, specified, &available)
}

/// 「base 不在清单里」时的定夺（纯函数，便于单测）。
///
/// - 调用方**没提**模型 → 用账户默认模型（没有「用户选了 A 却给 B」的问题）；
/// - 调用方**指名**了但清单里没有 → 报错，绝不替换。
fn decide_against_list(
    base: String,
    requested: &str,
    specified: bool,
    available: &[String],
) -> Result<String, String> {
    if !specified {
        return Ok(super::auth::pick_default_model(available).unwrap_or(base));
    }
    Err(unavailable_model_message(requested, available))
}

/// 「这个模型不在你账户里」的错误文案：把账户真实可用的模型一并列出。
/// 用公共 ID 展示（`claude-sonnet-4-5`），客户端配的就是这个形态。
fn unavailable_model_message(requested: &str, available: &[String]) -> String {
    let names: Vec<String> = available
        .iter()
        .map(|model| kiro_model_to_public_model_id(model))
        .collect();
    format!(
        "Model \"{requested}\" is not available for this account. Available: {}.",
        names.join(", ")
    )
}

// ============ 路由实现 ============

fn handle_health(request: Request, _config: &ProxyConfig, _auth: &Auth) {
    // 健康检查只暴露最少信息：不含端口、默认模型、认证来源/令牌路径等细节
    let body = json!({ "ok": true, "service": "kiro2api" });
    json_response(request, 200, &body);
}

fn handle_models(request: Request, config: &ProxyConfig, auth: &Auth) {
    if !check_proxy_auth(&request, config) {
        return error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }

    let profile_arn = match resolve_profile_arn(auth) {
        Ok(Some(arn)) => arn,
        Ok(None) => {
            return error_response(
                request,
                400,
                "Missing Kiro profile ARN. 请先登录 Kiro IDE 或设置 KIRO_PROFILE_ARN。",
                "invalid_request_error",
            );
        }
        Err(e) => return error_response(request, 502, &e, "api_error"),
    };

    let response = match kiro_post(
        &auth.http,
        auth,
        &config.management_url,
        "KiroControlPlaneBearerService.ListAvailableModels",
        &json!({ "origin": "AI_EDITOR", "profileArn": profile_arn }),
    ) {
        Ok(response) => response,
        Err(e) => return error_response(request, 502, &e, "api_error"),
    };
    let status = response.status();
    let data: Value = response.json().unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        return error_response(
            request,
            502,
            &format!("ListAvailableModels failed: {status}"),
            "api_error",
        );
    }

    let mut items: Vec<Value> = Vec::new();
    if let Some(models) = data.get("models").and_then(|v| v.as_array()) {
        for model in models {
            let schema = model.get("additionalModelRequestFieldsSchema").unwrap_or(&Value::Null);
            let kiro_id = model.get("modelId").and_then(|v| v.as_str()).unwrap_or("");
            let public_id = kiro_model_to_public_model_id(kiro_id);
            let effort_levels = get_supported_effort_levels(schema);
            items.push(json!({
                "id": public_id,
                "kiro_model_id": kiro_id,
                "resolvedModel": public_id,
                "resolved_model": public_id,
                "object": "model",
                "type": "model",
                "owned_by": "kiro",
                "display_name": public_display_name(model.get("modelName").and_then(|v| v.as_str()).unwrap_or(kiro_id)),
                "input_modalities": model.get("supportedInputTypes").and_then(|v| v.as_array()).map(|arr| arr.iter().filter_map(|t| t.as_str().map(|s| s.to_lowercase())).collect::<Vec<_>>()).unwrap_or_default(),
                "supportsEffort": !effort_levels.is_empty(),
                "supports_effort": !effort_levels.is_empty(),
                "supportedEffortLevels": effort_levels,
                "supported_effort_levels": effort_levels,
                "supportsAdaptiveThinking": schema.get("properties").and_then(|p| p.get("thinking")).is_some(),
                "supports_adaptive_thinking": schema.get("properties").and_then(|p| p.get("thinking")).is_some(),
            }));
        }
    }

    let body = json!({
        "object": "list",
        "data": items,
        "has_more": false,
        "first_id": items.first().and_then(|v| v.get("id")).and_then(|v| v.as_str()).unwrap_or(""),
        "last_id": items.last().and_then(|v| v.get("id")).and_then(|v| v.as_str()).unwrap_or(""),
    });
    json_response(request, 200, &body);
}

fn handle_count_tokens(mut request: Request, config: &ProxyConfig) {
    if !check_proxy_auth(&request, config) {
        return error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }
    let body = match read_json_body(&mut request) {
        Ok(body) => body,
        Err(error) => return respond_body_error(request, error),
    };
    let text = json!({
        "system": body.get("system").unwrap_or(&Value::Null),
        "messages": body.get("messages").unwrap_or(&Value::Null),
        "tools": body.get("tools").unwrap_or(&Value::Null),
    })
    .to_string();
    json_response(request, 200, &json!({ "input_tokens": estimate_tokens(&text) }));
}

/// 图片下载客户端只建一次：连接池跨请求复用，避免每个带图请求都重新握手。
static MEDIA_FETCHER: std::sync::OnceLock<Result<HttpImageFetcher, String>> =
    std::sync::OnceLock::new();

/// 把请求体里的公网图片 URL 换成 `data:` 内联，返回替换个数。
///
/// 三条协议统一在这里收口：以前 Anthropic 路径遇到 http 图片直接 400、OpenAI 路径
/// 静默丢图，同一个请求换个协议结果就不一样。现在要么下载成功、要么给出明确原因，
/// 下游 transform 也只需要认识 base64 一种形态。
fn normalize_media(body: &mut Value) -> Result<usize, String> {
    let fetcher = MEDIA_FETCHER.get_or_init(HttpImageFetcher::new);
    let fetcher = fetcher.as_ref().map_err(|reason| reason.clone())?;
    normalize_image_urls(body, fetcher)
}

fn handle_messages(
    mut request: Request,
    config: &ProxyConfig,
    router: &Arc<AccountRouter>,
    health: Arc<ProxyHealth>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    if !check_proxy_auth(&request, config) {
        return error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }

    let mut body = match read_json_body(&mut request) {
        Ok(body) => body,
        Err(error) => return respond_body_error(request, error),
    };
    let is_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);

    // 在任何 Kiro 认证恢复、模型解析或 profile 发现前先原子去重。
    // follower 因而既不占 GenerateAssistantResponse 许可，也不触发 Kiro 控制面/运行时请求。
    let dedup_entry = if is_stream {
        let key = DedupStore::fingerprint(&body, "anthropic");
        match dedup.acquire(key) {
            DedupAcquire::Leader(entry) => Some(entry),
            DedupAcquire::Replay(bytes) => return respond_replayed_sse(request, bytes),
            DedupAcquire::Failed => {
                return error_response(
                    request,
                    502,
                    "The in-progress request with the same body failed.",
                    "api_error",
                );
            }
            DedupAcquire::TimedOut => {
                return error_response(
                    request,
                    504,
                    "Timed out waiting for the in-progress request with the same body.",
                    "api_error",
                );
            }
        }
    } else {
        None
    };

    // 会话标识要在媒体归一化前算：指纹只看首条用户文本，不该被图片下载结果影响。
    let session_key = routing::session_key(&request, &body);

    // 公网图片下载放在去重之后：follower 直接重放 leader 的结果，不必重复出网。
    if let Err(e) = normalize_media(&mut body) {
        if let Some(entry) = &dedup_entry {
            dedup.mark_failed(entry);
        }
        return error_response(request, 400, &e, "invalid_request_error");
    }

    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let plan = RequestPlan::new(
        Arc::clone(router),
        session_key,
        body.clone(),
        model.to_string(),
        config,
    );
    // 选号（新会话按剩余积分最多者，老会话粘性）+ 重试风暴预检 + 按该账号构建出站请求。
    let initial = match plan.start(Some(&health)) {
        Ok(initial) => initial,
        Err(failure) => {
            if let Some(entry) = &dedup_entry {
                dedup.mark_failed(entry);
            }
            return match failure {
                PrepFailure::Client(e) => {
                    error_response(request, 400, &e, "invalid_request_error")
                }
                PrepFailure::Upstream(e) => {
                    health.record_failure();
                    error_response(request, 502, &e, "api_error")
                }
                PrepFailure::Unavailable(e) => {
                    error_response(request, 429, &e, "rate_limit_error")
                }
            };
        }
    };

    let id = format!("msg_{}", Uuid::new_v4().to_string().replace('-', ""));
    let response_model = if model.is_empty() {
        initial.kiro_model.clone()
    } else {
        model.to_string()
    };

    let recovery_spec = ToolRecoverySpec::from_body(&body);

    // 先发 SSE 头/message_start，再请求 Kiro；文本按节奏拆开，改善“整包突发”观感
    if is_stream {
        return respond_sse_stream_fetch(
            request,
            id,
            response_model,
            plan,
            initial,
            recovery_spec,
            health,
            dedup_entry,
            dedup,
            active_requests,
        );
    }

    let Some(_permit) = try_acquire_request(&active_requests, MAX_CONCURRENT_REQUESTS) else {
        return error_response(
            request,
            429,
            "Too many concurrent requests.",
            "rate_limit_error",
        );
    };

    let events = match generate_with_failover(&plan, initial, config, &health, "[handle_messages]")
    {
        Ok(events) => events,
        Err((status, error_type, message)) => {
            return error_response(request, status, &message, error_type);
        }
    };
    let mut collected = collect_kiro_text(&events);
    collected.tool_uses.retain(|tool| {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        let input = tool.get("input").unwrap_or(&Value::Null);
        recovery_spec.validates_input(name, input)
    });
    let (visible_text, mut protocol_leak_detected) = sanitize_protocol_text(&collected.text);
    collected.text = visible_text;
    for part in &mut collected.ordered_content {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let raw = part.get("text").and_then(Value::as_str).unwrap_or("");
        let (visible, detected) = sanitize_protocol_text(raw);
        protocol_leak_detected |= detected;
        if let Some(text) = part.get_mut("text") {
            *text = Value::String(visible);
        }
    }
    collected.stop_reason = normalize_stop_reason(
        &collected.stop_reason,
        !collected.tool_uses.is_empty(),
        protocol_leak_detected,
    )
    .to_string();
    let response = anthropic_message_response_with_tools(
        &id,
        &response_model,
        &collected.text,
        &collected.thinking,
        collected.thinking_signature.as_deref(),
        &collected.ordered_content,
        &collected.tool_uses,
        &collected.stop_reason,
        &recovery_spec,
    );
    health.record_success();
    json_response(request, 200, &response);
}

// ============ OpenAI 兼容入口 ============

/// `GET /openai/v1/models` —— OpenAI 形状的模型列表。
///
/// 与 `handle_models` 走同一个上游控制面调用，但只回 `{object,data[]}`，
/// 且每项仅保留 OpenAI 规范字段（`id` / `object` / `created` / `owned_by`）。
/// 额外字段（effort 能力、模态）不外泄 —— OpenAI SDK 会严格反序列化列表项。
fn handle_openai_models(request: Request, config: &ProxyConfig, auth: &Auth) {
    if !check_proxy_auth(&request, config) {
        return openai_error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }

    let profile_arn = match resolve_profile_arn(auth) {
        Ok(Some(arn)) => arn,
        Ok(None) => {
            return openai_error_response(
                request,
                400,
                "Missing Kiro profile ARN. 请先登录 Kiro IDE 或设置 KIRO_PROFILE_ARN。",
                "invalid_request_error",
            );
        }
        Err(e) => return openai_error_response(request, 502, &e, "api_error"),
    };

    let response = match kiro_post(
        &auth.http,
        auth,
        &config.management_url,
        "KiroControlPlaneBearerService.ListAvailableModels",
        &json!({ "origin": "AI_EDITOR", "profileArn": profile_arn }),
    ) {
        Ok(response) => response,
        Err(e) => return openai_error_response(request, 502, &e, "api_error"),
    };
    let status = response.status();
    let data: Value = response.json().unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        return openai_error_response(
            request,
            502,
            &format!("ListAvailableModels failed: {status}"),
            "api_error",
        );
    }

    let created = now_unix_secs();
    let mut items: Vec<Value> = Vec::new();
    if let Some(models) = data.get("models").and_then(|v| v.as_array()) {
        for model in models {
            let kiro_id = model.get("modelId").and_then(|v| v.as_str()).unwrap_or("");
            if kiro_id.is_empty() {
                continue;
            }
            let public_id = kiro_model_to_public_model_id(kiro_id);
            let display_name = public_display_name(
                model.get("modelName").and_then(|v| v.as_str()).unwrap_or(kiro_id),
            );
            items.push(openai_model_entry(&public_id, &display_name, created));
        }
    }

    json_response(request, 200, &openai_models_list(&items));
}

/// `POST /openai/v1/chat/completions` —— OpenAI 兼容对话。
///
/// 流程与 `handle_messages` 对齐：鉴权 → 读体 → 去重 → 健康自检 → 解析模型/ARN →
/// 构造上游请求体。差异只在两端：
/// - 入参先用 `openai_request_to_anthropic` 归一化成 Anthropic 结构；
/// - 出参按 OpenAI 形状构造（非流式直接组装，流式见 `respond_openai_sse_stream_fetch`）。
///
/// 归一化后的 body 会作为去重指纹、工具恢复 schema（`ToolRecoverySpec`）、
/// 模型解析的共同输入，因此这些环节无需感知 OpenAI 协议。
fn handle_openai_chat_completions(
    mut request: Request,
    config: &ProxyConfig,
    router: &Arc<AccountRouter>,
    health: Arc<ProxyHealth>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    if !check_proxy_auth(&request, config) {
        return openai_error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }

    let mut raw_body = match read_json_body(&mut request) {
        Ok(body) => body,
        Err(error) => return respond_openai_body_error(request, error),
    };

    // 必须在转换前归一化：OpenAI 的 image_url 转换层只认 data: URL，
    // 公网 URL 到那里会被丢掉（就是以前的静默丢图）。
    if let Err(e) = normalize_media(&mut raw_body) {
        return openai_error_response(request, 400, &e, "invalid_request_error");
    }

    let body = match openai_request_to_anthropic(&raw_body) {
        Ok(body) => body,
        Err(e) => return openai_error_response(request, 400, &e, "invalid_request_error"),
    };

    let is_stream = raw_body
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 去重键用归一化后的 body：同一语义的 OpenAI / Anthropic 请求因此天然共享同一个 key，
    // 混合使用两种协议的客户端也能命中彼此的缓存。
    let dedup_entry = if is_stream {
        let key = DedupStore::fingerprint(&body, "openai");
        match dedup.acquire(key) {
            DedupAcquire::Leader(entry) => Some(entry),
            DedupAcquire::Replay(bytes) => return respond_replayed_sse(request, bytes),
            DedupAcquire::Failed => {
                return openai_error_response(
                    request,
                    502,
                    "The in-progress request with the same body failed.",
                    "api_error",
                );
            }
            DedupAcquire::TimedOut => {
                return openai_error_response(
                    request,
                    504,
                    "Timed out waiting for the in-progress request with the same body.",
                    "api_error",
                );
            }
        }
    } else {
        None
    };

    let session_key = routing::session_key(&request, &raw_body);

    let requested_model = raw_body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let plan = RequestPlan::new(
        Arc::clone(router),
        session_key,
        body.clone(),
        requested_model.to_string(),
        config,
    );
    let initial = match plan.start(Some(&health)) {
        Ok(initial) => initial,
        Err(failure) => {
            if let Some(entry) = &dedup_entry {
                dedup.mark_failed(entry);
            }
            return match failure {
                PrepFailure::Client(e) => {
                    openai_error_response(request, 400, &e, "invalid_request_error")
                }
                PrepFailure::Upstream(e) => {
                    health.record_failure();
                    openai_error_response(request, 502, &e, "api_error")
                }
                PrepFailure::Unavailable(e) => {
                    openai_error_response(request, 429, &e, "rate_limit_error")
                }
            };
        }
    };

    // OpenAI 的 id 惯例是 `chatcmpl-…`，用与 Anthropic 路径不同的前缀便于日志区分来源
    let id = format!("chatcmpl-{}", Uuid::new_v4().to_string().replace('-', ""));
    let response_model = if requested_model.is_empty() {
        initial.kiro_model.clone()
    } else {
        requested_model.to_string()
    };

    let recovery_spec = ToolRecoverySpec::from_body(&body);

    if is_stream {
        return respond_openai_sse_stream_fetch(
            request,
            id,
            response_model,
            SseFlavor::Chat,
            plan,
            initial,
            recovery_spec,
            health,
            dedup_entry,
            dedup,
            active_requests,
        );
    }

    let Some(_permit) = try_acquire_request(&active_requests, MAX_CONCURRENT_REQUESTS) else {
        return openai_error_response(
            request,
            429,
            "Too many concurrent requests.",
            "rate_limit_error",
        );
    };

    let events = match generate_with_failover(&plan, initial, config, &health, "[openai]") {
        Ok(events) => events,
        Err((status, error_type, message)) => {
            return openai_error_response(request, status, &message, error_type);
        }
    };

    let mut collected = collect_kiro_text(&events);
    collected.tool_uses.retain(|tool| {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        let input = tool.get("input").unwrap_or(&Value::Null);
        recovery_spec.validates_input(name, input)
    });
    let (visible_text, mut protocol_leak_detected) = sanitize_protocol_text(&collected.text);
    collected.text = visible_text;
    for part in &mut collected.ordered_content {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let raw = part.get("text").and_then(Value::as_str).unwrap_or("");
        let (visible, detected) = sanitize_protocol_text(raw);
        protocol_leak_detected |= detected;
        if let Some(text) = part.get_mut("text") {
            *text = Value::String(visible);
        }
    }
    collected.stop_reason = normalize_stop_reason(
        &collected.stop_reason,
        !collected.tool_uses.is_empty(),
        protocol_leak_detected,
    )
    .to_string();

    // 复用 Anthropic 的响应装配：它负责工具恢复（antml 泄漏、schema 校验）、
    // thinking 块与 stop_reason 终裁。拿到规范 content[] 后再翻译成 OpenAI 形状，
    // 避免在两条路径上各维护一份恢复逻辑。
    let anthropic_response = anthropic_message_response_with_tools(
        &id,
        &response_model,
        &collected.text,
        &collected.thinking,
        collected.thinking_signature.as_deref(),
        &collected.ordered_content,
        &collected.tool_uses,
        &collected.stop_reason,
        &recovery_spec,
    );
    let content = anthropic_response
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let stop_reason = anthropic_response
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn");

    let response = openai_chat_completion(
        &id,
        &response_model,
        &content,
        &collected.thinking,
        stop_reason,
        estimate_tokens(&collected.text),
    );
    health.record_success();
    json_response(request, 200, &response);
}

/// `POST /openai/v1/responses` —— Responses API 兼容对话（Codex CLI 的入口）。
///
/// 流程与 `handle_openai_chat_completions` 完全对齐，差异只有两端：
/// - 入参先用 `responses_request_to_anthropic` 归一化（内部经过一层 Chat 折算）；
/// - 出参按 Responses 形状构造（流式是带 type 的事件序列，非流式是完整 response 对象）。
///
/// 去重指纹的协议标签用 `responses` 而不是 `openai`：两条入口的 SSE 字节不同，
/// 不能让 Responses 请求重放到一次 chat/completions 的缓存流上。
fn handle_openai_responses(
    mut request: Request,
    config: &ProxyConfig,
    router: &Arc<AccountRouter>,
    health: Arc<ProxyHealth>,
    dedup: Arc<DedupStore>,
    active_requests: Arc<AtomicUsize>,
) {
    if !check_proxy_auth(&request, config) {
        return openai_error_response(request, 401, "Invalid proxy API key.", "authentication_error");
    }

    let mut raw_body = match read_json_body(&mut request) {
        Ok(body) => body,
        Err(error) => return respond_openai_body_error(request, error),
    };

    // 同 Chat 路径：`input_image` 的公网 URL 必须在转换前落成 base64。
    if let Err(e) = normalize_media(&mut raw_body) {
        return openai_error_response(request, 400, &e, "invalid_request_error");
    }

    let body = match responses_request_to_anthropic(&raw_body) {
        Ok(body) => body,
        Err(e) => return openai_error_response(request, 400, &e, "invalid_request_error"),
    };

    // 官方 stream 默认 false；Codex 恒显式带 stream=true。
    let is_stream = raw_body
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 思考展示开关只影响出参形状，不影响上游请求，所以不进 `body` 的指纹 ——
    // 但两条「同一个 body、一个关思考一个不关」的流不能互相重放，故把开关
    // 并进协议标签：`responses` / `responses+reasoning` 是两个不同的缓冲。
    let emit_reasoning = wants_reasoning_summary(&raw_body);
    let dedup_label = if emit_reasoning {
        "responses+reasoning"
    } else {
        "responses"
    };

    let dedup_entry = if is_stream {
        let key = DedupStore::fingerprint(&body, dedup_label);
        match dedup.acquire(key) {
            DedupAcquire::Leader(entry) => Some(entry),
            DedupAcquire::Replay(bytes) => return respond_replayed_sse(request, bytes),
            DedupAcquire::Failed => {
                return openai_error_response(
                    request,
                    502,
                    "The in-progress request with the same body failed.",
                    "api_error",
                );
            }
            DedupAcquire::TimedOut => {
                return openai_error_response(
                    request,
                    504,
                    "Timed out waiting for the in-progress request with the same body.",
                    "api_error",
                );
            }
        }
    } else {
        None
    };

    let session_key = routing::session_key(&request, &raw_body);

    let requested_model = raw_body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let plan = RequestPlan::new(
        Arc::clone(router),
        session_key,
        body.clone(),
        requested_model.to_string(),
        config,
    );
    let initial = match plan.start(Some(&health)) {
        Ok(initial) => initial,
        Err(failure) => {
            if let Some(entry) = &dedup_entry {
                dedup.mark_failed(entry);
            }
            return match failure {
                PrepFailure::Client(e) => {
                    openai_error_response(request, 400, &e, "invalid_request_error")
                }
                PrepFailure::Upstream(e) => {
                    health.record_failure();
                    openai_error_response(request, 502, &e, "api_error")
                }
                PrepFailure::Unavailable(e) => {
                    openai_error_response(request, 429, &e, "rate_limit_error")
                }
            };
        }
    };

    // Responses 的 id 惯例是 `resp-…`
    let id = format!("resp_{}", Uuid::new_v4().to_string().replace('-', ""));
    let response_model = if requested_model.is_empty() {
        initial.kiro_model.clone()
    } else {
        requested_model.to_string()
    };

    let recovery_spec = ToolRecoverySpec::from_body(&body);

    if is_stream {
        return respond_openai_sse_stream_fetch(
            request,
            id,
            response_model,
            SseFlavor::Responses { emit_reasoning },
            plan,
            initial,
            recovery_spec,
            health,
            dedup_entry,
            dedup,
            active_requests,
        );
    }

    let Some(_permit) = try_acquire_request(&active_requests, MAX_CONCURRENT_REQUESTS) else {
        return openai_error_response(
            request,
            429,
            "Too many concurrent requests.",
            "rate_limit_error",
        );
    };

    let events = match generate_with_failover(&plan, initial, config, &health, "[responses]") {
        Ok(events) => events,
        Err((status, error_type, message)) => {
            if let Some(entry) = &dedup_entry {
                dedup.mark_failed(entry);
            }
            return openai_error_response(request, status, &message, error_type);
        }
    };

    let mut collected = collect_kiro_text(&events);
    collected.tool_uses.retain(|tool| {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        let input = tool.get("input").unwrap_or(&Value::Null);
        recovery_spec.validates_input(name, input)
    });
    let (visible_text, mut protocol_leak_detected) = sanitize_protocol_text(&collected.text);
    collected.text = visible_text;
    for part in &mut collected.ordered_content {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let raw = part.get("text").and_then(Value::as_str).unwrap_or("");
        let (visible, detected) = sanitize_protocol_text(raw);
        protocol_leak_detected |= detected;
        if let Some(text) = part.get_mut("text") {
            *text = Value::String(visible);
        }
    }
    collected.stop_reason = normalize_stop_reason(
        &collected.stop_reason,
        !collected.tool_uses.is_empty(),
        protocol_leak_detected,
    )
    .to_string();

    // 与 chat 非流式同一策略：先装配规范 content[]（工具恢复、thinking 终裁在Anthropic
    // 形状上完成），再整体翻译成 Responses 的 output items。
    let anthropic_response = anthropic_message_response_with_tools(
        &id,
        &response_model,
        &collected.text,
        &collected.thinking,
        collected.thinking_signature.as_deref(),
        &collected.ordered_content,
        &collected.tool_uses,
        &collected.stop_reason,
        &recovery_spec,
    );
    let content = anthropic_response
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let output = build_responses_output(&content, emit_reasoning);
    let response = responses_completed_response(
        &id,
        &response_model,
        output,
        estimate_tokens(&collected.text),
    );
    health.record_success();
    json_response(request, 200, &response);
}

fn respond_openai_body_error(request: Request, error: BodyReadError) {
    match error {
        BodyReadError::TooLarge => openai_error_response(
            request,
            413,
            "Request body too large.",
            "invalid_request_error",
        ),
        BodyReadError::Invalid(message) => openai_error_response(
            request,
            400,
            &format!("Invalid JSON body: {message}"),
            "invalid_request_error",
        ),
    }
}

/// `now()` 的秒级 Unix 时间戳（OpenAI 的 `created` 字段单位为秒）。
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::eventstream::build_frame;

    // ── 模型解析：只报错，不替换 ──

    /// 清单拿不到时按请求原样透传：这是「无法判断」，不是替换。
    ///
    /// 反面对照是曾经的行为——拿不到清单就换成账户默认模型，客户端完全看不出来。
    #[test]
    fn model_resolution_passes_request_through_when_list_is_unavailable() {
        let auth = Auth::new(
            std::env::temp_dir().join(format!("k2a-no-creds-{}", Uuid::new_v4())),
            None,
            String::new(),
            String::new(),
        );
        let resolved = resolve_kiro_model(&auth, "glm-5", "auto")
            .expect("清单不可用时不报错，按请求透传");
        assert_eq!(resolved, "glm-5");
    }

    /// Claude 系走新出站通道：账户清单已不含 Claude，清单校验对它们直接放行
    /// （由新通道显式裁决，见 upstream_responses），不走「不可用」报错。
    #[test]
    fn claude_models_bypass_the_account_list() {
        let auth = Auth::new(
            std::env::temp_dir().join(format!("k2a-no-creds-{}", Uuid::new_v4())),
            None,
            String::new(),
            String::new(),
        );
        for requested in ["claude-opus-5.5", "claude-sonnet-4-5", "claude-haiku-4.5"] {
            let resolved = resolve_kiro_model(&auth, requested, "auto")
                .unwrap_or_else(|e| panic!("{requested} 必须放行: {e}"));
            assert_eq!(resolved, normalize_kiro_model(Some(requested), "auto"));
        }
    }

    /// 不可用时的错误文案必须把账户真实可用的模型列出来，客户端才知道该改什么。
    /// 展示的是公共 ID（`claude-sonnet-4-5`），不是上游的点号 ID。
    #[test]
    fn unavailable_model_message_lists_available_public_ids() {
        let available = vec![
            "claude-sonnet-4.5".to_string(),
            "gpt-5.6-sol".to_string(),
        ];
        let message = unavailable_model_message("claude-opus-5.5", &available);
        assert!(message.contains("claude-opus-5.5"), "{message}");
        assert!(message.contains("claude-sonnet-4-5"), "{message}");
        assert!(message.contains("gpt-5.6-sol"), "{message}");
    }

    /// 指名要的模型不在清单里 → 报错，不替换。
    #[test]
    fn specified_model_outside_the_list_is_rejected() {
        let available = vec!["claude-sonnet-5.5".to_string(), "gpt-5.6-sol".to_string()];
        let outcome = decide_against_list(
            "claude-opus-3".to_string(),
            "claude-opus-3",
            true,
            &available,
        );
        let message = outcome.expect_err("指名但不可用必须报错");
        assert!(message.contains("claude-opus-3"), "{message}");
        // 清单展示的是 /v1/models 里那个形态（5.x 本身就是点号 id）
        assert!(message.contains("claude-sonnet-5.5"), "{message}");
    }

    /// 客户端没提模型 → 用账户默认模型，这不属于「换掉用户的选择」。
    #[test]
    fn unspecified_model_uses_an_available_default() {
        let available = vec!["gpt-5.6-sol".to_string(), "claude-sonnet-5.5".to_string()];
        let resolved = decide_against_list("auto".to_string(), "", false, &available)
            .expect("没提模型不该报错");
        assert_eq!(resolved, "claude-sonnet-5.5");
    }

    /// 把一组上游事件编成 event stream 字节后喂给真实的增量出参管道。
    ///
    /// 断言必须走「帧编码 → 增量解析 → SSE 出参」，不能直接对事件向量调发射函数：
    /// 早期那版缓冲发射器正是因为绕开了管道才让「带工具就整段缓冲」活了下来。
    fn anthropic_sse_from_events(events: &[KiroEvent], spec: ToolRecoverySpec) -> String {
        let mut bytes = Vec::new();
        for event in events {
            bytes.extend_from_slice(&build_frame(&event.event_type, &event.payload));
        }
        anthropic_sse_from_reader(Cursor::new(bytes), spec)
    }

    fn anthropic_sse_from_reader(reader: impl Read, spec: ToolRecoverySpec) -> String {
        let mut out = String::new();
        pipe_kiro_body_to_anthropic_sse(reader, spec, |chunk| out.push_str(&chunk));
        out
    }

    /// 把出参里的正文 delta 依序拼回整段文本。
    ///
    /// 不能直接 `out.find("原文")`：正文分片边界由工具恢复守卫决定（可能切在词中间），
    /// 断言落在原始字节上就会假失败。
    fn sse_text(out: &str) -> String {
        let mut text = String::new();
        for line in out.lines() {
            let Some(payload) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if let Some(chunk) = value.pointer("/delta/text").and_then(Value::as_str) {
                text.push_str(chunk);
            }
        }
        text
    }

    #[test]
    fn reasoning_only_turn_still_gets_visible_text() {
        // 复刻 WorkBuddy 上的空白回合：上游只给思考 + END_TURN，没有正文也没有工具调用。
        // 客户端不把 reasoning 当回答，所以必须补一条可见正文，不能静默收尾。
        let events = vec![
            KiroEvent {
                event_type: "reasoningContentEvent".to_string(),
                payload: json!({ "reasoningText": { "text": "先想想这么做对不对。" } }),
            },
            KiroEvent {
                event_type: "metadataEvent".to_string(),
                payload: json!({ "stopReason": "END_TURN" }),
            },
        ];
        let out = anthropic_sse_from_events(&events, ToolRecoverySpec::default());
        assert!(out.contains("\"type\":\"thinking\""));
        assert!(
            out.contains("reasoning only"),
            "只有思考的回合必须补可见正文: {out}"
        );
        assert!(out.contains("\"stop_reason\":\"end_turn\""));
    }

    #[test]
    fn text_only_turn_has_no_trailing_empty_turn_error() {
        // 回归：关闭正文块时会把 text_block_index 置空，旧判据据此认定「没发出可见内容」，
        // 于是每个正常回答的结尾都多出一段 `API Error: empty assistant response`。
        let events = vec![
            KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": "答案在这里" }),
            },
            KiroEvent {
                event_type: "metadataEvent".to_string(),
                payload: json!({ "stopReason": "END_TURN" }),
            },
        ];
        let out = anthropic_sse_from_events(&events, ToolRecoverySpec::default());
        assert_eq!(sse_text(&out), "答案在这里");
        assert!(
            !out.contains("API Error"),
            "正常回合不该补错误正文: {out}"
        );
        let blocks = out
            .lines()
            .filter(|line| *line == "event: content_block_start")
            .count();
        assert_eq!(blocks, 1, "只该有一个正文块: {out}");
        assert!(out.contains("\"stop_reason\":\"end_turn\""));
    }

    /// 一次只吐一帧的 reader：用来观察「出参是否在上游读完之前就开始写」。
    struct FrameAtATime {
        frames: Vec<Vec<u8>>,
        cursor: usize,
        reads: Arc<AtomicUsize>,
    }

    impl Read for FrameAtATime {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.cursor >= self.frames.len() {
                return Ok(0);
            }
            let frame = &self.frames[self.cursor];
            assert!(frame.len() <= buf.len(), "测试帧必须小于读缓冲");
            buf[..frame.len()].copy_from_slice(frame);
            self.cursor += 1;
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(frame.len())
        }
    }

    #[test]
    fn tools_request_streams_before_upstream_eof() {
        // 回归：带 tools 的请求曾被整条 `read_to_end` 后才吐第一个字，
        // 表现就是「等很久，然后整段答案一次性出现」——常被误判成模型不支持流式。
        // 这条用例盯的是「正文 delta 必须在上游读完之前发出」，与总耗时无关。
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }]
        }));
        let events = vec![
            KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": "第一段" }),
            },
            KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": "第二段" }),
            },
            KiroEvent {
                event_type: "toolUseEvent".to_string(),
                payload: json!({
                    "toolUseId": "call_stream",
                    "name": "Bash",
                    "input": { "command": "ls" },
                    "stop": true
                }),
            },
            KiroEvent {
                event_type: "metadataEvent".to_string(),
                payload: json!({ "stopReason": "TOOL_USE" }),
            },
        ];
        let frames = events
            .iter()
            .map(|event| build_frame(&event.event_type, &event.payload))
            .collect::<Vec<_>>();
        let total = frames.len();
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = FrameAtATime {
            frames,
            cursor: 0,
            reads: Arc::clone(&reads),
        };

        let mut out = String::new();
        let mut first_text_at = None;
        pipe_kiro_body_to_anthropic_sse(reader, spec, |chunk| {
            if first_text_at.is_none() && chunk.contains("\"text_delta\"") {
                first_text_at = Some(reads.load(Ordering::SeqCst));
            }
            out.push_str(&chunk);
        });

        let at = first_text_at.expect("必须发出正文 delta");
        assert!(
            at < total,
            "正文 delta 必须在上游读完（共 {total} 帧）之前发出，实际已读 {at} 帧"
        );
        assert!(sse_text(&out).contains("第一段"));
        assert!(out.contains("call_stream"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn empty_turn_fallback_prefers_the_most_specific_reason() {
        assert!(empty_turn_fallback("tool_use", true, true, Some("\"Bash\" (no call id)"))
            .contains("model called tool \"Bash\" (no call id)"));
        assert!(empty_turn_fallback("tool_use", true, true, None).contains("protocol leak"));
        assert!(empty_turn_fallback("tool_use", false, true, None).contains("claimed tool_use"));
        assert!(empty_turn_fallback("end_turn", false, true, None).contains("reasoning only"));
        assert!(empty_turn_fallback("end_turn", false, false, None).contains("empty assistant response"));
    }

    #[test]
    fn normalize_request_target_accepts_origin_and_absolute_forms() {
        // origin-form 原样返回
        assert_eq!(normalize_request_target("/v1/messages"), "/v1/messages");
        assert_eq!(normalize_request_target("/health?x=1"), "/health?x=1");
        // absolute-form：客户端经 HTTP 代理发送时出现（RFC 9112 要求服务端接受）
        assert_eq!(
            normalize_request_target("http://127.0.0.1:39871/v1/messages"),
            "/v1/messages"
        );
        assert_eq!(
            normalize_request_target("https://example.com/health?x=1"),
            "/health?x=1"
        );
        // scheme 大小写不敏感；只有 authority 时等价于根路径
        assert_eq!(normalize_request_target("HTTP://127.0.0.1:1/"), "/");
        assert_eq!(normalize_request_target("http://127.0.0.1:39871"), "/");
        // 普通相对路径（非 absolute-form）不受影响
        assert_eq!(normalize_request_target("v1/messages"), "v1/messages");
        assert_eq!(normalize_request_target("httpnot://x/y"), "httpnot://x/y");
    }

    #[test]
    fn concurrency_permit_enforces_limit_and_releases() {
        let active = Arc::new(AtomicUsize::new(0));
        let first = try_acquire_request(&active, 1).expect("first permit");
        assert!(try_acquire_request(&active, 1).is_none());
        drop(first);
        assert!(try_acquire_request(&active, 1).is_some());
    }

    #[test]
    fn oversized_body_is_rejected_with_413() {
        let mut handle = start_proxy(test_config(39872)).expect("proxy starts");
        let client = reqwest::blocking::Client::new();
        let body = vec![b'x'; MAX_REQUEST_BODY_BYTES + 1];
        let response = client
            .post(format!("http://127.0.0.1:{}/v1/messages", handle.port))
            .header("x-api-key", "test-key")
            .body(body)
            .send()
            .unwrap();
        assert_eq!(response.status(), 413);
        handle.stop();
    }

    #[test]
    fn dedup_acquire_elects_exactly_one_concurrent_leader() {
        use std::sync::Barrier;

        let store = Arc::new(DedupStore::new());
        let barrier = Arc::new(Barrier::new(16));
        let leaders = Arc::new(AtomicUsize::new(0));
        let replays = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for _ in 0..16 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let leaders = Arc::clone(&leaders);
            let replays = Arc::clone(&replays);
            threads.push(thread::spawn(move || {
                barrier.wait();
                match store.acquire_with_limits(
                    42,
                    Duration::from_secs(1),
                    Duration::from_secs(1),
                ) {
                    DedupAcquire::Leader(entry) => {
                        leaders.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(40));
                        store.append(&entry, b"complete-sse");
                        assert!(store.mark_completed(&entry));
                    }
                    DedupAcquire::Replay(bytes) => {
                        assert_eq!(bytes, b"complete-sse");
                        replays.fetch_add(1, Ordering::SeqCst);
                    }
                    DedupAcquire::Failed => panic!("leader unexpectedly failed"),
                    DedupAcquire::TimedOut => panic!("follower unexpectedly timed out"),
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(leaders.load(Ordering::SeqCst), 1);
        assert_eq!(replays.load(Ordering::SeqCst), 15);
    }

    #[test]
    fn dedup_follower_waits_past_old_short_window_and_replays() {
        assert!(DEDUP_FOLLOWER_WAIT > Duration::from_secs(5));
        let store = Arc::new(DedupStore::new());
        let entry = match store.acquire_with_limits(
            7,
            Duration::from_millis(400),
            Duration::from_secs(1),
        ) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };
        let follower_store = Arc::clone(&store);
        let started = Instant::now();
        let follower = thread::spawn(move || {
            follower_store.acquire_with_limits(
                7,
                Duration::from_millis(400),
                Duration::from_secs(1),
            )
        });
        thread::sleep(Duration::from_millis(80));
        store.append(&entry, b"late-complete");
        assert!(store.mark_completed(&entry));
        match follower.join().unwrap() {
            DedupAcquire::Replay(bytes) => assert_eq!(bytes, b"late-complete"),
            other => panic!("expected replay, got {other:?}"),
        }
        assert!(started.elapsed() >= Duration::from_millis(60));
    }

    #[test]
    fn dedup_ttl_starts_when_producer_completes() {
        let store = DedupStore::new();
        let entry = match store.acquire_with_limits(
            8,
            Duration::from_millis(100),
            Duration::from_millis(30),
        ) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };
        thread::sleep(Duration::from_millis(45));
        store.append(&entry, b"finished");
        assert!(store.mark_completed(&entry));
        assert!(matches!(
            store.acquire_with_limits(
                8,
                Duration::from_millis(100),
                Duration::from_millis(30)
            ),
            DedupAcquire::Replay(_)
        ));
        thread::sleep(Duration::from_millis(40));
        let replacement = match store.acquire_with_limits(
            8,
            Duration::from_millis(100),
            Duration::from_millis(30),
        ) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected new leader after TTL, got {other:?}"),
        };
        assert!(store.mark_failed(&replacement));
    }

    #[test]
    fn normal_reader_eof_cannot_overwrite_completed_entry() {
        let store = DedupStore::new();
        let entry = match store.acquire(9) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };
        store.append(&entry, b"event: message_stop\n\n");
        assert!(store.mark_completed(&entry));

        let (tx, rx) = mpsc::channel();
        tx.send(Vec::new()).unwrap();
        let gone = Arc::new(AtomicBool::new(false));
        let mut reader = ChannelReader {
            rx,
            current: Vec::new(),
            pos: 0,
            eof: false,
            client_gone: Some(Arc::clone(&gone)),
        };
        let mut byte = [0u8; 1];
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
        drop(reader);
        assert!(gone.load(Ordering::Acquire));
        assert!(matches!(store.acquire(9), DedupAcquire::Replay(_)));
    }

    #[test]
    fn disconnected_client_still_gets_one_complete_replay_buffer() {
        let store = DedupStore::new();
        let entry = match store.acquire(10) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };
        store.append(&entry, b"start|");
        let (_tx, rx) = mpsc::channel();
        let gone = Arc::new(AtomicBool::new(false));
        drop(ChannelReader {
            rx,
            current: Vec::new(),
            pos: 0,
            eof: false,
            client_gone: Some(Arc::clone(&gone)),
        });
        assert!(gone.load(Ordering::Acquire));
        store.append(&entry, b"delta|");
        store.append(&entry, b"stop");
        assert!(store.mark_completed(&entry));
        assert!(!store.mark_failed(&entry));
        match store.acquire(10) {
            DedupAcquire::Replay(bytes) => assert_eq!(bytes, b"start|delta|stop"),
            other => panic!("expected complete replay, got {other:?}"),
        }
    }

    #[test]
    fn dedup_overflow_blocks_followers_until_leader_finishes() {
        let store = Arc::new(DedupStore::new());
        let entry = match store.acquire(11) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };
        store.append(&entry, vec![b'x'; DEDUP_BUFFER_CAP].as_ref());
        store.append(&entry, b"overflow");

        let follower_store = Arc::clone(&store);
        let (result_tx, result_rx) = mpsc::channel();
        let follower = thread::spawn(move || {
            let result = follower_store.acquire_with_limits(
                11,
                Duration::from_millis(500),
                Duration::from_secs(1),
            );
            result_tx.send(result).unwrap();
        });
        assert!(result_rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert!(store.mark_completed(&entry));
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(500)).unwrap(),
            DedupAcquire::Failed
        ));
        follower.join().unwrap();
        let replacement = match store.acquire(11) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("a later request should become leader, got {other:?}"),
        };
        assert!(store.mark_failed(&replacement));
    }

    #[test]
    fn dedup_fingerprint_is_stable_and_distinct() {
        let a = json!({ "model": "claude", "messages": [{ "role": "user", "content": "hi" }], "stream": true });
        let b = json!({ "model": "claude", "messages": [{ "role": "user", "content": "hi" }], "stream": true });
        let c = json!({ "model": "claude", "messages": [{ "role": "user", "content": "hi!" }], "stream": true });
        assert_eq!(
            DedupStore::fingerprint(&a, "anthropic"),
            DedupStore::fingerprint(&b, "anthropic")
        );
        assert_ne!(
            DedupStore::fingerprint(&a, "anthropic"),
            DedupStore::fingerprint(&c, "anthropic")
        );
    }

    #[test]
    fn dedup_fingerprint_separates_protocols() {
        // OpenAI 请求会先归一化成 Anthropic 结构，两者可能得到同一个 body；
        // 但 dedup buffer 里存的字节形状不同（OpenAI chunk vs Anthropic SSE 事件），
        // 因此协议必须参与指纹，否则 follower 会拿到另一种格式的缓冲。
        let body = json!({ "model": "claude", "messages": [{ "role": "user", "content": "hi" }] });
        assert_ne!(
            DedupStore::fingerprint(&body, "anthropic"),
            DedupStore::fingerprint(&body, "openai")
        );
        // 同协议内仍然稳定
        assert_eq!(
            DedupStore::fingerprint(&body, "openai"),
            DedupStore::fingerprint(&body, "openai")
        );
    }

    #[test]
    fn nameless_tool_use_event_is_not_emitted_as_block() {
        assert!(new_native_tool_block("call_1", "").is_none());
        assert!(new_native_tool_block("", "Bash").is_none());
    }

    /// OpenAI 侧：模型只发工具名、不发任何入参分片时，必须判成合法空入参 `{}`。
    ///
    /// 实测（live）：请求 `get_current_time`（无参数 schema）时，toolUseEvent 只带 name，
    /// 不带 input —— 若把「没收到入参」当作残缺，这条调用每次都会被回退成错误正文。
    /// 这里直接断言判定口径：空/纯空白 arguments 归一为 `{}` 后能否通过 schema 校验。
    #[test]
    fn empty_openai_tool_arguments_are_valid_empty_object() {
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "get_current_time",
                "description": "Get the current local time",
                "input_schema": { "type": "object", "properties": {} }
            }]
        }));

        for raw in ["", "   ", "\n"] {
            let trimmed = raw.trim();
            let parsed = if trimmed.is_empty() {
                Some(json!({}))
            } else {
                serde_json::from_str::<Value>(trimmed).ok()
            };
            assert!(
                parsed
                    .as_ref()
                    .is_some_and(|input| spec.validates_input("get_current_time", input)),
                "empty arguments must normalize to {{}} and pass schema, raw={raw:?}"
            );
        }
    }

    /// OpenAI 侧：残缺 arguments 会解析失败 —— 这是「整轮结束后回退」判据的输入。
    #[test]
    fn truncated_openai_tool_arguments_fail_validation() {
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "Bash",
                "description": "Run a command",
                "input_schema": {
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"]
                }
            }]
        }));

        // 半截 JSON：即便 trim 后非空也解析不出来
        let parsed = serde_json::from_str::<Value>("{\"command\":").ok();
        assert!(parsed.is_none(), "truncated JSON must not parse");
        assert!(
            !parsed
                .as_ref()
                .is_some_and(|input| spec.validates_input("Bash", input)),
            "truncated arguments must fail validation"
        );

        // 能解析但违反 schema（缺 required）也算不合法
        let parsed = serde_json::from_str::<Value>("{}").ok();
        assert!(
            !parsed
                .as_ref()
                .is_some_and(|input| spec.validates_input("Bash", input)),
            "missing required field must fail validation"
        );
    }

    /// Host 校验必须带上被拒的具体取值，否则线上 400 无法定位。
    #[test]
    fn loopback_host_violation_reports_offending_value() {
        // 合法：回环 + 端口 / 不带端口 / IPv6 括号形式
        for ok in ["127.0.0.1:5050", "127.0.0.1", "localhost:8080", "[::1]:5050"] {
            assert!(
                loopback_host_violation(ok).is_none(),
                "{ok} should be accepted as loopback"
            );
        }
        // 非法：DNS rebinding 场景，原因里必须能看到原始取值
        let reason = loopback_host_violation("evil.example.com")
            .expect("foreign host must be rejected");
        assert!(
            reason.contains("evil.example.com"),
            "reason should quote the offending host: {reason}"
        );
        let reason = loopback_host_violation("").expect("empty host must be rejected");
        assert!(!reason.is_empty());
    }

    #[test]
    fn complete_native_tool_buffers_until_valid_json_stop() {
        let mut block = new_native_tool_block("call_1", "Bash").expect("valid tool");
        assert!(matches!(
            update_native_tool(&mut block, Some(&json!("{\"command\":")), false),
            NativeToolUpdate::Pending
        ));
        match update_native_tool(&mut block, Some(&json!("\"ls\"}")), true) {
            NativeToolUpdate::Complete(tool) => {
                assert_eq!(tool["id"], "call_1");
                assert_eq!(tool["name"], "Bash");
                assert_eq!(tool["input"]["command"], "ls");
            }
            other => panic!("expected complete tool, got {other:?}"),
        }
    }

    #[test]
    fn closed_native_tool_ignores_late_delta_and_duplicate_stop() {
        let mut block = new_native_tool_block("call_1", "Bash").expect("valid tool");
        assert!(matches!(
            update_native_tool(&mut block, Some(&json!("{\"command\":\"ls\"}")), true),
            NativeToolUpdate::Complete(_)
        ));
        assert!(matches!(
            update_native_tool(&mut block, Some(&json!("late")), false),
            NativeToolUpdate::Pending
        ));
        assert!(matches!(
            update_native_tool(&mut block, None, true),
            NativeToolUpdate::Pending
        ));
    }

    #[test]
    fn invalid_native_tool_json_never_becomes_tool_use() {
        let mut block = new_native_tool_block("call_bad", "Bash").expect("valid tool shell");
        assert!(matches!(
            update_native_tool(&mut block, Some(&json!("{\"command\":")), true),
            NativeToolUpdate::Invalid
        ));
    }

    #[test]
    fn tool_round_streams_text_first_and_appends_tools_at_the_end() {
        // 正文与工具交错时不再追求「块顺序与上游逐字一致」：正文必须边收边发，
        // 而工具块只有整轮校验完才能决定发还是不发（发出的块撤不回）。
        // 取舍是「首字延迟」优先 —— 顺带把工具块统一收到末尾，正文之间的先后仍然保序。
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "Bash",
                "input_schema": {
                    "type": "object",
                    "required": ["command"],
                    "properties": { "command": { "type": "string" } },
                    "additionalProperties": false
                }
            }]
        }));
        let events = vec![
            KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": "before" }),
            },
            KiroEvent {
                event_type: "toolUseEvent".to_string(),
                payload: json!({
                    "toolUseId": "call_order",
                    "name": "Bash",
                    "input": { "command": "ls" },
                    "stop": true
                }),
            },
            KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": "after" }),
            },
        ];
        let out = anthropic_sse_from_events(&events, spec);
        // 正文被合成同一个块（工具事件不再打断正文块），内容必须一字不少。
        assert_eq!(sse_text(&out), "beforeafter", "{out}");
        let last_text_delta = out.rfind("\"text\":").expect("必须发出正文");
        let tool = out.find("call_order").expect("必须发出工具块");
        assert!(
            last_text_delta < tool,
            "工具块应统一追加在正文之后: {out}"
        );
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn tool_event_without_stop_is_finalized_at_eof() {
        // 上游可能省略 `stop`：EOF 时只要入参已是完整对象，就按完整工具收下。
        // 早期缓冲路径会把它判成残缺整轮丢掉，实际是上游省略了结束标记而已。
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }]
        }));
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "call_open",
                "name": "Bash",
                "input": { "command": "side-effect" }
            }),
        }];
        let out = anthropic_sse_from_events(&events, spec);
        assert!(out.contains("\"type\":\"tool_use\""), "应补成完整工具块: {out}");
        assert!(out.contains("call_open"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
        assert!(!out.contains("incomplete tool call"));
    }

    /// 从 SSE 输出里取出首个 input_json_delta 的 partial_json 并解码成 JSON。
    fn first_tool_input(out: &str) -> Value {
        let mark = "\"partial_json\":\"";
        let start = out.find(mark).expect("应存在 input_json_delta") + mark.len();
        let bytes = out.as_bytes();
        let mut end = start;
        while end < bytes.len() {
            match bytes[end] {
                b'\\' => end += 2,
                b'"' => break,
                _ => end += 1,
            }
        }
        let unescaped: String =
            serde_json::from_str(&format!("\"{}\"", &out[start..end])).expect("partial_json 应可解码");
        serde_json::from_str(&unescaped).expect("入参应是合法 JSON")
    }

    #[test]
    fn tool_events_repair_antml_polluted_input() {
        // 真实样本（会话 791513c9 第 374 行）：上游把 antml 参数序列半解析成
        // `{"-B":"3\">\n<parameter name=\"-n\">true", ...}`，`-B` 该是 number 却成了 string。
        // 旧行为整轮报 "incomplete tool call"；现在应按 schema 重建出干净入参。
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "Grep",
                "input_schema": {
                    "type": "object",
                    "required": ["pattern"],
                    "properties": {
                        "pattern": { "type": "string" },
                        "output_mode": { "type": "string" },
                        "-B": { "type": "number" },
                        "-n": { "type": "boolean" }
                    }
                }
            }]
        }));
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "toolu_bdrk_polluted",
                "name": "Grep",
                "input": {
                    "-B": "3\">\n<parameter name=\"-n\">true",
                    "output_mode": "content",
                    "pattern": "RequiredArgsConstructor\""
                },
                "stop": true
            }),
        }];
        let out = anthropic_sse_from_events(&events, spec);
        assert!(!out.contains("incomplete tool call"), "不应再整轮失败: {out}");
        assert!(out.contains("toolu_bdrk_polluted"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
        assert_eq!(
            first_tool_input(&out),
            json!({
                "-B": 3,
                "-n": true,
                "output_mode": "content",
                "pattern": "RequiredArgsConstructor"
            })
        );
    }

    #[test]
    fn tool_events_accept_tuple_schema_and_tolerate_opaque_schema() {
        // 真实样本（2026-09-10 16:07，会话 75fd38f7）：AskUserQuestion 的 schema 是元组形态
        // （draft-7 序列化成数组形式的 `items`），旧校验器读不懂 → 任何入参都被判非法 →
        // 整轮被替换成 "model returned an incomplete tool call"。
        let questions = json!({
            "questions": [{
                "header": "实现方式",
                "multiSelect": false,
                "question": "采用哪种实现方式？",
                "options": [
                    { "description": "只用来发现子账户列表", "label": "复用现有 fundAccount→userId 查询（推荐）" },
                    { "description": "内部直接初始化全部数据", "label": "新增 initAllDataBatchByFundAccountOnly" }
                ]
            }]
        });
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "AskUserQuestion",
                "input_schema": {
                    "type": "object",
                    "required": ["questions"],
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": [{
                                "type": "object",
                                "required": ["question", "header", "options", "multiSelect"],
                                "properties": {
                                    "question": { "type": "string" },
                                    "header": { "type": "string" },
                                    "multiSelect": { "type": "boolean" },
                                    "options": {
                                        "type": "array",
                                        "items": [
                                            {
                                                "type": "object",
                                                "required": ["label", "description"],
                                                "properties": {
                                                    "label": { "type": "string" },
                                                    "description": { "type": "string" }
                                                }
                                            },
                                            {
                                                "type": "object",
                                                "required": ["label", "description"],
                                                "properties": {
                                                    "label": { "type": "string" },
                                                    "description": { "type": "string" }
                                                }
                                            }
                                        ]
                                    }
                                }
                            }]
                        }
                    }
                }
            }]
        }));
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "toolu_bdrk_ask",
                "name": "AskUserQuestion",
                "input": questions.clone(),
                "stop": true
            }),
        }];
        let out = anthropic_sse_from_events(&events, spec);
        assert!(!out.contains("incomplete tool call"), "不应整轮失败: {out}");
        assert!(out.contains("toolu_bdrk_ask"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
        assert_eq!(first_tool_input(&out), questions);

        // 兜底：schema 带本校验器不认识的写法时，也不能把整轮打成错误（放行给客户端校验）
        let opaque = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "Opaque",
                "input_schema": { "type": "object", "x-vendor-extension": true }
            }]
        }));
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "toolu_bdrk_opaque",
                "name": "Opaque",
                "input": { "anything": 1 },
                "stop": true
            }),
        }];
        let out = anthropic_sse_from_events(&events, opaque);
        assert!(!out.contains("incomplete tool call"), "schema 读不懂时应放行: {out}");
        assert!(out.contains("toolu_bdrk_opaque"));
        assert_eq!(first_tool_input(&out), json!({ "anything": 1 }));
    }

    #[test]
    fn tool_events_pass_through_schema_violating_input() {
        // 真实 case（2026-09-10 17:16，会话 75fd38f7）：入参对不上 schema 时，旧行为会把整轮
        // 替换成 "model returned an incomplete tool call"。客户端自己会做权威校验 ——
        // 单条工具报错可恢复（模型能读到错误并重试），整轮报废不可恢复，所以必须放行。
        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "name": "Bash",
                "input_schema": {
                    "type": "object",
                    "required": ["command"],
                    "properties": { "command": { "type": "string" } },
                    "additionalProperties": false
                }
            }]
        }));
        let wrong_key = json!({ "cmd": "ls" });
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "call_schema_bad",
                "name": "Bash",
                "input": wrong_key.clone(),
                "stop": true
            }),
        }];
        let out = anthropic_sse_from_events(&events, spec);
        assert!(!out.contains("incomplete tool call"), "不应整轮失败: {out}");
        assert!(out.contains("call_schema_bad"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
        assert_eq!(first_tool_input(&out), wrong_key);
    }

    #[test]
    fn tool_events_accept_real_ask_user_question_schema() {
        // 端到端复刻 16:07 / 17:16 的 AskUserQuestion 故障：用从本地 CLI 抓到的**真实** schema，
        // 正常的入参必须原样透出成 tool_use，而不是整轮错误文本。
        let tool: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/ask_user_question_tool.json"))
                .unwrap();
        let questions = json!({
            "questions": [{
                "header": "重构范围",
                "multiSelect": false,
                "options": [
                    {
                        "description": "只给 AssetAdminReqVO 补上 fundAccount 字段，让 queryStockAssetProfitForAdminV1 优先用传入的 fundAccount，不用 userId 反查；其余接口保持用 userId，不动。",
                        "label": "仅这一个接口 query-stockAssetInfo/v1"
                    },
                    {
                        "description": "把 accountCacheService.getAccountList(userId)/holdCacheService.getHoldList(userId) 这两个查询入口，从按 userId 改造成按 fundAccount 查询，所有调用方统一收敛到 fundAccount 语义。",
                        "label": "整个 SecAssetFirstServiceV1 计算内核都改成主用 fundAccount"
                    }
                ],
                "question": "这次重构的范围选哪个？"
            }]
        });
        let spec = ToolRecoverySpec::from_body(&json!({ "tools": [tool] }));
        let events = vec![KiroEvent {
            event_type: "toolUseEvent".to_string(),
            payload: json!({
                "toolUseId": "toolu_bdrk_ask_real",
                "name": "AskUserQuestion",
                "input": questions.clone(),
                "stop": true
            }),
        }];
        let out = anthropic_sse_from_events(&events, spec);
        assert!(!out.contains("incomplete tool call"), "不应整轮失败: {out}");
        assert!(out.contains("toolu_bdrk_ask_real"));
        assert!(out.contains("\"stop_reason\":\"tool_use\""));
        assert_eq!(first_tool_input(&out), questions);
    }

    #[test]
    fn metadata_tool_use_without_complete_tool_downgrades_to_end_turn() {        let metadata_reason = map_kiro_stop_reason("TOOL_USE");
        assert_eq!(
            normalize_stop_reason(&metadata_reason, false, false),
            "end_turn"
        );
    }

    #[test]
    fn streamed_error_is_text_before_normal_terminal_events() {
        let mut out = String::new();
        finish_sse_after_error(|chunk| out.push_str(&chunk), "upstream failed");
        assert!(!out.contains("event: error"));
        let text = out.find("event: content_block_start").unwrap();
        let delta = out.find("event: message_delta").unwrap();
        let stop = out.find("event: message_stop").unwrap();
        assert!(text < delta && delta < stop);
    }

    #[test]
    fn recovered_tools_continue_indexes_after_visible_text_block() {
        let blocks = vec![
            json!({"type":"tool_use","id":"call_bash","name":"Bash","input":{"command":"ls"}}),
            json!({"type":"tool_use","id":"call_read","name":"Read","input":{"file_path":"a.ts"}}),
        ];
        // index 0 已由前置正常正文占用。
        let mut counter = 1usize;
        let mut out = String::new();
        emit_tool_blocks_sse(&blocks, &mut counter, &mut out);

        assert_eq!(counter, 3);
        assert!(out.contains("\"index\":1"));
        assert!(out.contains("\"index\":2"));
        assert!(!out.contains("\"index\":0"));
        assert!(out.contains("\"name\":\"Bash\""));
        assert!(out.contains("\"name\":\"Read\""));
    }

    #[test]
    fn protocol_guard_blocks_marker_split_across_chunks() {
        let mut guard = ProtocolTextGuard::default();
        let mut visible = guard.push("正常结论。\nassistant to=func");
        visible.push_str(&guard.push("tions.Bash (commentary)\nNo."));
        visible.push_str(&guard.finish());

        assert_eq!(visible, "正常结论。\n");
        assert!(guard.detected());
    }

    #[test]
    fn protocol_guard_preserves_normal_text() {
        let mut guard = ProtocolTextGuard::default();
        let mut visible = guard.push("正常的 assistant 工具说明");
        visible.push_str(&guard.finish());

        assert_eq!(visible, "正常的 assistant 工具说明");
        assert!(!guard.detected());
    }

    #[test]
    fn non_stream_protocol_text_is_sanitized() {
        let (visible, detected) =
            sanitize_protocol_text("正常结论。\nassistant to=functions.Bash (commentary)\nNo.");

        assert_eq!(visible, "正常结论。\n");
        assert!(detected);
    }

    #[test]
    fn channel_reader_streams_chunks() {
        let (tx, rx) = mpsc::sync_channel(4);
        tx.send(b"hello ".to_vec()).unwrap();
        tx.send(b"world".to_vec()).unwrap();
        tx.send(Vec::new()).unwrap();
        drop(tx);
        let mut reader = ChannelReader {
            rx,
            current: Vec::new(),
            pos: 0,
            eof: false,
            client_gone: None,
        };
        let mut buf = String::new();
        reader.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello world");
    }

    #[test]
    fn channel_reader_drop_only_sets_client_gone() {
        let dedup = DedupStore::new();
        let key = 42u64;
        let entry = match dedup.acquire(key) {
            DedupAcquire::Leader(entry) => entry,
            other => panic!("expected leader, got {other:?}"),
        };

        let (_tx, rx) = mpsc::sync_channel::<Vec<u8>>(4);
        let client_gone = Arc::new(AtomicBool::new(false));
        let reader = ChannelReader {
            rx,
            current: Vec::new(),
            pos: 0,
            eof: false,
            client_gone: Some(Arc::clone(&client_gone)),
        };
        drop(reader);

        assert!(client_gone.load(Ordering::Acquire));
        let state = entry.state.lock().unwrap();
        assert!(matches!(&state.status, DedupStatus::InFlight));
        drop(state);
        dedup.append(&entry, b"complete-after-disconnect");
        assert!(dedup.mark_completed(&entry));
        assert!(matches!(dedup.acquire(key), DedupAcquire::Replay(_)));
    }

    /// 起一个只回一次给定字节的本地 HTTP 服务，返回其 URL。
    /// 正文写完即关闭连接 = 干净 EOF —— 正是「上游在事件之间断流」的模拟方式。
    fn serve_bytes_once(body: Vec<u8>) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(&body);
        });
        format!("http://{addr}/")
    }

    fn completed_snapshot(frames: &[String]) -> Value {
        frames
            .iter()
            .find(|f| f.starts_with("event: response.completed"))
            .and_then(|f| f.split_once("\ndata: "))
            .map(|(_, data)| serde_json::from_str::<Value>(data.trim_end()).unwrap())
            .expect("completed event must be present")
    }

    #[test]
    fn responses_pipe_marks_incomplete_when_eof_has_no_metadata() {
        use crate::kiro::eventstream::build_frame;

        let mut body =
            build_frame("assistantResponseEvent", &json!({ "content": "回答了一半" }));
        body.extend(build_frame("assistantResponseEvent", &json!({ "content": "就断了" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            response,
            ToolRecoverySpec::default(),
            "resp_trunc",
            "gpt-5.2-codex",
            true,
            |frame| frames.push(frame),
        );

        // EOF 干净没报错 —— 旧实现正是在这里静默 completed 的
        assert!(clean);
        let snapshot = completed_snapshot(&frames);
        assert_eq!(snapshot["response"]["status"], "completed", "{snapshot}");
        assert_eq!(
            snapshot["response"]["incomplete_details"]["reason"], "max_tokens",
            "无 metadataEvent 必须按截断标记: {snapshot}"
        );
        assert!(
            frames.iter().any(|f| f.contains("回答了一半")),
            "半截正文仍要正常发出"
        );
    }

    #[test]
    fn responses_pipe_completes_normally_with_metadata() {
        use crate::kiro::eventstream::build_frame;

        let mut body =
            build_frame("assistantResponseEvent", &json!({ "content": "完整回答" }));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            response,
            ToolRecoverySpec::default(),
            "resp_ok",
            "gpt-5.2-codex",
            true,
            |frame| frames.push(frame),
        );

        assert!(clean);
        let snapshot = completed_snapshot(&frames);
        assert_eq!(snapshot["response"]["status"], "completed", "{snapshot}");
        assert!(
            snapshot["response"]["incomplete_details"].is_null(),
            "带 metadataEvent 的正常完成不得标截断: {snapshot}"
        );
    }

    /// 上游的 reasoningContentEvent 必须变成 reasoning item 的 summary 事件 ——
    /// Codex 只认 `reasoning_summary_text.*` 这一路，丢掉就看不到思考过程。
    #[test]
    fn responses_pipe_emits_reasoning_summary() {
        use crate::kiro::eventstream::build_frame;

        let mut body = build_frame(
            "reasoningContentEvent",
            &json!({ "reasoningText": { "text": "先看一眼目录。" } }),
        );
        body.extend(build_frame(
            "assistantResponseEvent",
            &json!({ "content": "看完了" }),
        ));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            response,
            ToolRecoverySpec::default(),
            "resp_think",
            "gpt-5.2-codex",
            true,
            |frame| frames.push(frame),
        );

        assert!(clean);
        let delta = frames
            .iter()
            .find(|f| f.starts_with("event: response.reasoning_summary_text.delta"))
            .expect("思考增量必须外发");
        assert!(delta.contains("先看一眼目录。"), "{delta}");

        let snapshot = completed_snapshot(&frames);
        let output = snapshot["response"]["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "reasoning", "{snapshot}");
        assert_eq!(output[0]["summary"][0]["text"], "先看一眼目录。");
        assert_eq!(output[1]["type"], "message");
        assert_eq!(output[1]["content"][0]["text"], "看完了");

        // 思考 item 的 output_index 必须是 0，正文接在 1：顺序错了 Codex 会把
        // 正文渲染在思考之前（它是按 index 顺序拼 output 的）
        let reasoning_added = frames
            .iter()
            .find(|f| f.contains("\"type\":\"reasoning\""))
            .expect("reasoning item 必须开出来");
        assert!(reasoning_added.contains("\"output_index\":0"), "{reasoning_added}");
    }

    /// `reasoning.summary = "none"` 是用户显式关掉思考展示：整轮不发 reasoning item，
    /// 正文与工具调用照常。
    #[test]
    fn responses_pipe_respects_reasoning_none() {
        use crate::kiro::eventstream::build_frame;

        let mut body = build_frame(
            "reasoningContentEvent",
            &json!({ "reasoningText": { "text": "这段不该出现。" } }),
        );
        body.extend(build_frame(
            "assistantResponseEvent",
            &json!({ "content": "看完了" }),
        ));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            response,
            ToolRecoverySpec::default(),
            "resp_think_off",
            "gpt-5.2-codex",
            false,
            |frame| frames.push(frame),
        );

        assert!(clean);
        assert!(
            !frames
                .iter()
                .any(|f| f.starts_with("event: response.reasoning")),
            "关闭时不得出现任何 reasoning 事件"
        );
        let snapshot = completed_snapshot(&frames);
        let output = snapshot["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["content"][0]["text"], "看完了");
    }

    /// 第一次连接直接掐断（模拟建连后上游断流），第二次回完整事件流。
    fn serve_drop_then_bytes(body: Vec<u8>) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            {
                let (sock, _) = listener.accept().unwrap();
                drop(sock);
            }
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(&body);
        });
        format!("http://{addr}/")
    }

    /// 回归：上游首个数据块落地前的失败必须整体重做，且预读的首块数据要流入
    /// 管道 —— 缺了它客户端会看到凭空缺失的开头（2026-10-16 实测断流场景）。
    #[test]
    fn first_byte_failure_is_retried_and_seeded_chunk_flows() {
        use crate::kiro::eventstream::build_frame;

        let mut body = build_frame("assistantResponseEvent", &json!({ "content": "重试成功" }));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_drop_then_bytes(body);

        let mut attempts = 0;
        let seeded = kiro_post_seeded_with(
            "[test]",
            "body={}",
            || {
                attempts += 1;
                reqwest::blocking::get(&url).map_err(|e| e.to_string())
            },
        )
        .expect("第一次失败后重试应当成功并返回已提交的上游");
        assert_eq!(attempts, 2, "只应重试一次");

        let reader = match seeded {
            SeededUpstream::Seeded(reader) => reader,
            _ => panic!("expected SeededUpstream::Seeded"),
        };
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            reader,
            ToolRecoverySpec::default(),
            "resp_retry",
            "gpt-5.2-codex",
            true,
            |frame| frames.push(frame),
        );
        assert!(clean);
        assert!(
            frames.iter().any(|f| f.contains("重试成功")),
            "预读的首块数据必须流入管道: {frames:?}"
        );
    }

    /// 重试耗尽：连续失败到上限后把最后一次错误交回调用方（按原失败收尾）。
    #[test]
    fn first_byte_retry_exhausts_after_attempt_limit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..UPSTREAM_FIRST_BYTE_ATTEMPTS {
                let (sock, _) = listener.accept().unwrap();
                drop(sock);
            }
        });

        let mut attempts = 0;
        let result = kiro_post_seeded_with(
            "[test]",
            "body={}",
            || {
                attempts += 1;
                reqwest::blocking::get(format!("http://{addr}/")).map_err(|e| e.to_string())
            },
        );

        assert_eq!(attempts, UPSTREAM_FIRST_BYTE_ATTEMPTS);
        assert!(result.is_err());
    }

    /// 回归：声明 tools 后 guard 会把含 `{`/``` 的正文整段缓冲到 finish 归还，
    /// Responses 管道必须把归还的 Text 补发为正文 —— 否则 Codex 看到回复句中截断
    /// （上游其实已完整发出 + END_TURN + 干净 EOF，实测即此）。
    #[test]
    fn responses_pipe_emits_guard_buffered_text_when_tools_declared() {
        use crate::kiro::eventstream::build_frame;

        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "type": "function",
                "name": "shell",
                "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } },
            }],
        }));
        assert!(!spec.is_empty());

        let mut body = build_frame("assistantResponseEvent", &json!({ "content": "好的，" }));
        body.extend(build_frame(
            "assistantResponseEvent",
            &json!({ "content": "配置如 { 示例 } 所示。" }),
        ));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut frames = Vec::new();
        let clean = pipe_kiro_body_to_responses_sse(
            response,
            spec,
            "resp_guard_text",
            "gpt-5.2-codex",
            true,
            |frame| frames.push(frame),
        );

        assert!(clean);
        let joined: String = frames
            .iter()
            .filter_map(|f| {
                f.split_once("\ndata: ")
                    .and_then(|(_, data)| serde_json::from_str::<Value>(data.trim_end()).ok())
                    .filter(|frame| frame["type"] == "response.output_text.delta")
                    .and_then(|frame| frame["delta"].as_str().map(str::to_string))
            })
            .collect();
        assert_eq!(
            joined, "好的，配置如 { 示例 } 所示。",
            "缓冲的正文必须在收尾补发，客户端拿到的应是完整回复"
        );
        let snapshot = completed_snapshot(&frames);
        assert_eq!(snapshot["response"]["status"], "completed", "{snapshot}");
    }

    /// 同上，chat/completions 管道的同型回归。
    #[test]
    fn openai_pipe_emits_guard_buffered_text_when_tools_declared() {
        use crate::kiro::eventstream::build_frame;

        let spec = ToolRecoverySpec::from_body(&json!({
            "tools": [{
                "type": "function",
                "name": "shell",
                "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } },
            }],
        }));

        let mut body = build_frame("assistantResponseEvent", &json!({ "content": "好的，" }));
        body.extend(build_frame(
            "assistantResponseEvent",
            &json!({ "content": "配置如 { 示例 } 所示。" }),
        ));
        body.extend(build_frame("metadataEvent", &json!({ "stopReason": "END_TURN" })));
        let url = serve_bytes_once(body);

        let response = reqwest::blocking::get(&url).unwrap();
        let mut chunks: Vec<Value> = Vec::new();
        let clean = pipe_kiro_body_to_openai_sse(
            response,
            spec,
            "chat_guard_text",
            "gpt-5.2-codex",
            |frame| {
                if let Some(data) = frame.strip_prefix("data: ") {
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        chunks.push(v);
                    }
                }
            },
        );

        assert!(clean);
        let joined: String = chunks
            .iter()
            .filter_map(|c| {
                c["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(
            joined, "好的，配置如 { 示例 } 所示。",
            "缓冲的正文必须在收尾补发，客户端拿到的应是完整回复"
        );
        assert!(
            chunks
                .iter()
                .any(|c| c["choices"][0]["finish_reason"] == "stop"),
            "无工具调用应以 stop 收尾: {chunks:?}"
        );
    }

    /// 临时手工验证（非 CI）：模型解析只报错、不替换，且不再带降级响应头。
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_model_resolution -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_model_resolution() {
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5060,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "auto".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: crate::paths::kiro_sso_cache_dir(),
            profile_arn_override: None,
            multi_account: false,
        };
        let mut handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();
        let ask = |model: &str| {
            client
                .post(format!("http://127.0.0.1:{port}/v1/messages"))
                .header("x-api-key", "live-test-key")
                .json(&json!({
                    "model": model,
                    "max_tokens": 32,
                    "messages": [{ "role": "user", "content": "只回复两个字：你好" }],
                    "stream": false,
                }))
                .send()
                .unwrap()
        };

        // 账户里没有的模型：明确 400 + 列出可用模型，绝不换成别的模型
        let resp = ask("claude-opus-3");
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] unknown model status={status} body={}", text.chars().take(400).collect::<String>());
        assert_eq!(status.as_u16(), 400, "未知模型必须报 400: {text}");
        assert!(text.contains("is not available for this account"), "{text}");
        assert!(text.contains("claude-sonnet-5.5"), "错误文案要列出可用模型: {text}");

        // 可用模型：200，且响应里不再出现降级头
        let resp = ask("claude-sonnet-5.5");
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().unwrap();
        println!("[live] available model status={status} body={}", text.chars().take(200).collect::<String>());
        assert!(status.is_success(), "可用模型必须成功: {text}");
        assert!(
            headers.get("x-kiro-actual-model").is_none()
                && headers.get("x-kiro-requested-model").is_none(),
            "降级头已随降级逻辑一起删除"
        );

        handle.stop();
    }

    /// 临时手工验证（非 CI）：使用真实 Kiro SSO 凭据走一遍完整 Anthropic 协议链路。
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_proxy_roundtrip -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_proxy_roundtrip() {
        let sso_dir = crate::paths::kiro_sso_cache_dir();
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5050,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: sso_dir.clone(),
            profile_arn_override: None,
            multi_account: false,
        };
        let mut handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();

        // 1. /v1/models 走真实 ListAvailableModels
        let resp = client
            .get(format!("http://127.0.0.1:{port}/v1/models"))
            .header("x-api-key", "live-test-key")
            .send()
            .unwrap();
        println!("[live] /v1/models status={}", resp.status());
        let models: Value = resp.json().unwrap_or_else(|_| json!({}));
        println!("[live] models count={}", models["data"].as_array().map(|a| a.len()).unwrap_or(0));
        for m in models["data"].as_array().unwrap_or(&vec![]) {
            println!(
                "[live]   id={} kiro_model_id={} display={}",
                m["id"].as_str().unwrap_or(""),
                m["kiro_model_id"].as_str().unwrap_or(""),
                m["display_name"].as_str().unwrap_or(""),
            );
        }

        // 2. /v1/messages 非流式，最小请求（用真实可用模型）
        let body = json!({
            "model": "gpt-5.6-sol",
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "只回复两个字：你好" }],
            "stream": false,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(available model) status={}", status);
        println!(
            "[live] body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "non-2xx: {text}");

        // 3. 原生 Kiro tools → toolUseEvent → Anthropic tool_use
        let body = json!({
            "model": "gpt-5.6-sol",
            "messages": [{
                "role": "user",
                "content": "必须调用 get_current_time 工具，不要直接回答。"
            }],
            "tools": [{
                "name": "get_current_time",
                "description": "Get the current local time",
                "input_schema": {
                    "type": "object",
                    "properties": {}
                }
            }],
            "stream": false,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(native tool) status={}", status);
        println!(
            "[live] tool body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "native tool request failed: {text}");
        let tool_response: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(tool_response["stop_reason"], "tool_use");
        let tool_block = tool_response["content"]
            .as_array()
            .and_then(|blocks| blocks.iter().find(|b| b["type"] == "tool_use"))
            .expect("native tool_use block");
        assert_eq!(tool_block["name"], "get_current_time");
        let tool_use_id = tool_block["id"].as_str().unwrap().to_string();

        // 4. 工具结果回传第二轮（根治验证：toolResults 原生链路）
        let body = json!({
            "model": "gpt-5.6-sol",
            "messages": [
                {
                    "role": "user",
                    "content": "必须调用 get_current_time 工具，不要直接回答。"
                },
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": tool_use_id.clone(),
                        "name": "get_current_time",
                        "input": {}
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": "2026-08-11T23:59:00+08:00"
                    }]
                }
            ],
            "tools": [{
                "name": "get_current_time",
                "description": "Get the current local time",
                "input_schema": {
                    "type": "object",
                    "properties": {}
                }
            }],
            "stream": false,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(tool result roundtrip) status={}", status);
        println!(
            "[live] tool-result body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "tool result roundtrip failed: {text}");
        let followup: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(
            followup["stop_reason"], "tool_use",
            "second turn should consume tool result, not request another tool: {text}"
        );
        let followup_text = followup["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("");
        assert!(
            !followup_text.trim().is_empty(),
            "second turn should return assistant text: {text}"
        );

        // 5. 请求账户里不存在的模型 → 必须 400 且列出可用模型，绝不替换成别的模型
        let body = json!({
            "model": "claude-opus-3",
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "只回复一个字：好" }],
            "stream": false,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(unknown model) status={}", status);
        println!(
            "[live] body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert_eq!(status.as_u16(), 400, "未知模型必须报 400 而不是替换: {text}");
        assert!(
            text.contains("is not available for this account"),
            "错误文案要说明模型不可用: {text}"
        );

        // 5b. 上游新上的型号必须原样透传，不能被兜底逻辑静默降级。
        // 判据是响应里的 model 字段 —— 若被降级成 claude-opus-5，这里会看出差异。
        let body = json!({
            "model": "claude-opus-5.5",
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "只回复一个字：好" }],
            "stream": false,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(new model claude-opus-5.5) status={}", status);
        println!(
            "[live] body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "new model request failed: {text}");
        let new_model_response: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            new_model_response["model"], "claude-opus-5.5",
            "新版本模型被降级了：请求 claude-opus-5.5，响应用的是 {}",
            new_model_response["model"]
        );

        // 6. 流式 SSE + 原生 tool_use
        let body = json!({
            "model": "gpt-5.6-sol",
            "messages": [{
                "role": "user",
                "content": "必须调用 get_current_time 工具，不要直接回答。"
            }],
            "tools": [{
                "name": "get_current_time",
                "description": "Get the current local time",
                "input_schema": { "type": "object", "properties": {} }
            }],
            "stream": true,
        });
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /v1/messages(stream tool) status={}", status);
        println!(
            "[live] sse (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "stream tool request failed: {text}");
        assert!(text.contains("message_start") && text.contains("message_stop"), "SSE incomplete");
        assert!(
            text.contains("\"type\":\"tool_use\"") || text.contains("\"type\": \"tool_use\""),
            "stream should emit tool_use: {text}"
        );
        assert!(
            text.contains("input_json_delta"),
            "stream should emit input_json_delta: {text}"
        );
        assert!(
            text.contains("\"stop_reason\":\"tool_use\"")
                || text.contains("\"stop_reason\": \"tool_use\""),
            "stream stop_reason must be tool_use: {text}"
        );

        handle.stop();
        println!("[live] DONE");
    }

    /// 临时手工验证（非 CI）：Anthropic 协议**带 tools** 时是否真的边收边推。
    ///
    /// 这是「模型没有流式输出」的现场复现：只要整条上游被读完才吐，首字就会紧贴
    /// 结束时间（差值≈0）；正常应该是首字早早到、剩余时间都在持续推字。
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_anthropic_streams_with_tools -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_anthropic_streams_with_tools() {
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5052,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: crate::paths::kiro_sso_cache_dir(),
            profile_arn_override: None,
            multi_account: false,
        };
        let handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .unwrap();

        let body = json!({
            "model": "gpt-5.6-luna",
            "max_tokens": 600,
            "stream": true,
            "tools": [{
                "name": "get_current_time",
                "description": "Get the current local time",
                "input_schema": { "type": "object", "properties": {} }
            }],
            "messages": [{
                "role": "user",
                "content": "用中文写 20 行短句，每行一句关于秋天的描写，不要调用工具。"
            }],
        });

        let started = std::time::Instant::now();
        let mut resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "live-test-key")
            .json(&body)
            .send()
            .unwrap();
        assert!(resp.status().is_success(), "stream request failed: {}", resp.status());

        let mut raw = String::new();
        let mut buf = [0u8; 4096];
        let mut first_delta_at = None;
        let mut text_bytes = 0usize;
        loop {
            let n = resp.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            let chunk = String::from_utf8_lossy(&buf[..n]).to_string();
            if first_delta_at.is_none() && chunk.contains("\"text_delta\"") {
                first_delta_at = Some(started.elapsed());
            }
            text_bytes += chunk.matches("\"text_delta\"").count();
            raw.push_str(&chunk);
        }
        let finished_at = started.elapsed();
        let first = first_delta_at.expect("必须发出正文 delta");
        let head_gap = finished_at.saturating_sub(first);
        println!(
            "[live] 带工具流式：首字 {:?} / 收尾 {:?} / 尾段 {:?} / delta 数 {}",
            first, finished_at, head_gap, text_bytes
        );

        assert!(raw.contains("message_stop"), "SSE 必须正常收尾");
        assert!(!raw.contains("API Error"), "正常回合不该补错误正文");
        assert!(
            head_gap > std::time::Duration::from_millis(300),
            "整段缓冲才会让首字紧贴收尾（尾段仅 {head_gap:?}）"
        );
    }

    /// 临时手工验证（非 CI）：OpenAI 兼容入口走真实 Kiro 凭据的完整链路。
    ///
    /// 覆盖四件事：
    /// - `/openai/v1/models` 的列表形状（`object: "list"`，条目字段改用 OpenAI 命名）
    /// - 非流式 `chat.completion`（含 `finish_reason`、`prompt_tokens`/`completion_tokens`）
    /// - 流式 `chat.completion.chunk`（无 `event:` 行、以 `data: [DONE]` 终止）
    /// - OpenAI 工具调用往返（`tool_calls[].function.arguments` 是 **JSON 字符串**，
    ///   且 `role:"tool"` 的结果能喂回去触发第二轮）
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_openai_proxy_roundtrip -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_openai_proxy_roundtrip() {
        let sso_dir = crate::paths::kiro_sso_cache_dir();
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5051,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: sso_dir.clone(),
            profile_arn_override: None,
            multi_account: false,
        };
        let mut handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();

        // 1. /openai/v1/models：OpenAI 列表形状
        let resp = client
            .get(format!("http://127.0.0.1:{port}/openai/v1/models"))
            .header("authorization", "Bearer live-test-key")
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/models status={status}");
        println!(
            "[live] models body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "/openai/v1/models failed: {text}");
        let models: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(models["object"], "list");
        let entries = models["data"].as_array().expect("data array");
        assert!(!entries.is_empty(), "models list must not be empty");
        let first = &entries[0];
        assert_eq!(first["object"], "model");
        assert!(first["id"].is_string());
        assert!(first["owned_by"].is_string());
        assert!(first["created"].is_u64(), "model.created must be unix secs");
        // OpenAI 形状不应带 Anthropic 专有字段
        assert!(
            first.get("kiro_model_id").is_none() && models.get("has_more").is_none(),
            "OpenAI models response must not leak Anthropic fields: {models}"
        );
        let model = first["id"].as_str().unwrap().to_string();
        println!("[live] picked model={model}");

        // 2. 非流式 chat.completion
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("x-api-key", "live-test-key")
            .json(&json!({
                "model": model,
                "messages": [{ "role": "user", "content": "只回复两个字：你好" }],
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/chat/completions status={status}");
        println!(
            "[live] body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "non-stream completion failed: {text}");
        let completion: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(completion["object"], "chat.completion");
        assert!(
            completion["id"]
                .as_str()
                .unwrap_or("")
                .starts_with("chatcmpl-"),
            "id should carry chatcmpl- prefix: {completion}"
        );
        assert_eq!(completion["choices"][0]["index"], 0);
        assert_eq!(completion["choices"][0]["message"]["role"], "assistant");
        // 顶层不应有 Anthropic 字段
        assert!(
            completion.get("stop_reason").is_none() && completion.get("content").is_none(),
            "OpenAI completion must not leak Anthropic fields: {completion}"
        );
        let finish = completion["choices"][0]["finish_reason"].as_str().unwrap();
        assert!(
            ["stop", "length", "tool_calls"].contains(&finish),
            "unexpected finish_reason={finish}"
        );
        assert!(completion["usage"]["prompt_tokens"].is_u64());
        assert!(completion["usage"]["completion_tokens"].is_u64());
        assert!(completion["usage"]["total_tokens"].is_u64());
        let usage = &completion["usage"];
        assert_eq!(
            usage["prompt_tokens"].as_u64().unwrap() + usage["completion_tokens"].as_u64().unwrap(),
            usage["total_tokens"].as_u64().unwrap(),
            "total_tokens must equal prompt+completion: {usage}"
        );

        // 3. 非流式工具调用 → tool_calls 必须是 OpenAI 形状
        let tools = json!([{
            "type": "function",
            "function": {
                "name": "get_current_time",
                "description": "Get the current local time",
                "parameters": { "type": "object", "properties": {} }
            }
        }]);
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("x-api-key", "live-test-key")
            .json(&json!({
                "model": model,
                "messages": [{
                    "role": "user",
                    "content": "必须调用 get_current_time 工具，不要直接回答。"
                }],
                "tools": tools,
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/chat/completions(tool) status={status}");
        println!(
            "[live] tool body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "tool request failed: {text}");
        let tool_resp: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(tool_resp["choices"][0]["finish_reason"], "tool_calls");
        let message = &tool_resp["choices"][0]["message"];
        let call = message["tool_calls"]
            .as_array()
            .and_then(|c| c.first())
            .expect("tool_calls array");
        assert_eq!(call["type"], "function");
        assert_eq!(call["function"]["name"], "get_current_time");
        // 关键契约：arguments 是 JSON **字符串**，不是对象
        let raw_args = call["function"]["arguments"]
            .as_str()
            .expect("arguments must be a JSON string, not an object");
        let _parsed: Value = serde_json::from_str(raw_args).expect("arguments must be valid JSON");
        // 只有工具调用时 content 应为 null
        assert!(
            message["content"].is_null(),
            "content should be null when only tool_calls are returned: {message}"
        );
        let call_id = call["id"].as_str().unwrap().to_string();
        println!("[live] tool_call id={call_id} args={raw_args}");

        // 4. 工具结果回传第二轮：role:"tool" + tool_call_id
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("x-api-key", "live-test-key")
            .json(&json!({
                "model": model,
                "messages": [
                    {
                        "role": "user",
                        "content": "必须调用 get_current_time 工具，不要直接回答。"
                    },
                    {
                        "role": "assistant",
                        "content": Value::Null,
                        "tool_calls": [{
                            "id": call_id.clone(),
                            "type": "function",
                            "function": { "name": "get_current_time", "arguments": raw_args }
                        }]
                    },
                    {
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": "2026-08-11T23:59:00+08:00"
                    }
                ],
                "tools": tools,
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/chat/completions(tool roundtrip) status={status}");
        println!(
            "[live] tool-result body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "tool roundtrip failed: {text}");
        let followup: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(
            followup["choices"][0]["finish_reason"], "tool_calls",
            "second turn should consume the tool result, not request another tool: {text}"
        );
        let followup_text = followup["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        assert!(
            !followup_text.trim().is_empty(),
            "second turn should return assistant text: {text}"
        );

        // 5. 流式：chunk 形状 + [DONE] 终止 + 无 event: 行
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("x-api-key", "live-test-key")
            .json(&json!({
                "model": model,
                "messages": [{ "role": "user", "content": "从 1 数到 3，只输出数字。" }],
                "stream": true,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        assert_eq!(status, 200, "stream should return 200");
        assert!(resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .starts_with("text/event-stream"));
        let sse = resp.text().unwrap();
        println!("[live] sse (truncated): {}", sse.chars().take(800).collect::<String>());
        assert!(!sse.contains("event:"), "OpenAI SSE must not carry event: lines");
        assert!(
            sse.contains("chat.completion.chunk"),
            "stream must emit chunk objects: {sse}"
        );
        assert!(
            sse.trim_end().ends_with("data: [DONE]"),
            "stream must terminate with data: [DONE]: {sse}"
        );
        // 首帧应带 role，让客户端建立上下文
        let first_data = sse
            .lines()
            .find(|l| l.starts_with("data: ") && !l.contains("[DONE]"))
            .and_then(|l| serde_json::from_str::<Value>(l.trim_start_matches("data: ")).ok())
            .expect("first SSE data frame parses");
        assert_eq!(first_data["object"], "chat.completion.chunk");
        assert_eq!(first_data["choices"][0]["delta"]["role"], "assistant");
        // 每帧都必须是合法 JSON（不能有半截帧）
        let mut frames = 0usize;
        let mut saw_content = false;
        for line in sse.lines().filter(|l| l.starts_with("data: ")) {
            let payload = line.trim_start_matches("data: ").trim();
            if payload == "[DONE]" {
                continue;
            }
            let frame: Value = serde_json::from_str(payload)
                .unwrap_or_else(|e| panic!("non-JSON SSE frame ({e}): {payload}"));
            frames += 1;
            if frame["choices"][0]["delta"]["content"].is_string() {
                saw_content = true;
            }
        }
        assert!(frames > 0, "no SSE frames parsed");
        assert!(saw_content, "stream should deliver at least one content delta: {sse}");

        // 6. 流式 + 工具：arguments 以字符串分片增量下发
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("x-api-key", "live-test-key")
            .json(&json!({
                "model": model,
                "messages": [{
                    "role": "user",
                    "content": "必须调用 get_current_time 工具，不要直接回答。"
                }],
                "tools": tools,
                "stream": true,
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let sse = resp.text().unwrap();
        println!(
            "[live] stream tool sse (truncated): {}",
            sse.chars().take(800).collect::<String>()
        );
        assert!(sse.trim_end().ends_with("data: [DONE]"), "{sse}");
        let mut saw_tool_delta = false;
        let mut saw_tool_finish = false;
        for line in sse.lines().filter(|l| l.starts_with("data: ")) {
            let payload = line.trim_start_matches("data: ").trim();
            if payload == "[DONE]" {
                continue;
            }
            let frame: Value = serde_json::from_str(payload).expect("stream tool frame parses");
            let delta = &frame["choices"][0]["delta"];
            if let Some(calls) = delta["tool_calls"].as_array() {
                for c in calls {
                    if c["function"]["arguments"].is_string() {
                        saw_tool_delta = true;
                    }
                }
            }
            if frame["choices"][0]["finish_reason"] == "tool_calls" {
                saw_tool_finish = true;
            }
        }
        assert!(saw_tool_delta, "stream must emit tool_call deltas: {sse}");
        assert!(saw_tool_finish, "stream must finish with tool_calls: {sse}");

        handle.stop();
        println!("[live] OPENAI DONE");
    }

    /// 临时手工验证（非 CI）：Responses 入口走真实 Kiro 凭据的完整链路（Codex 的实际报文形状）。
    ///
    /// 覆盖四件事：
    /// - 非流式 `response`（`status: "completed"`、`output[]` 的 message item、usage）
    /// - 工具调用返回 `function_call` item（`arguments` 是 JSON **字符串**）
    /// - `function_call_output` 回传第二轮，能正常续写
    /// - 流式事件序列：`response.created` → 文本 delta → `response.completed`（带 usage），
    ///   全程带 `event:` 行与 `sequence_number`，没有 `[DONE]`
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_responses_proxy_roundtrip -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_responses_proxy_roundtrip() {
        let sso_dir = crate::paths::kiro_sso_cache_dir();
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5053,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: sso_dir.clone(),
            profile_arn_override: None,
            multi_account: false,
        };
        let mut handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();

        // 1. 非流式 response： Responses 形状而非 chat.completion
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer live-test-key")
            .json(&json!({
                "model": "gpt-5.2-codex",
                "instructions": "回答保持极短。",
                "input": "只回复两个字：你好",
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/responses status={status}");
        println!(
            "[live] body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "non-stream response failed: {text}");
        let completion: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(completion["object"], "response", "{completion}");
        assert!(
            completion["id"].as_str().unwrap_or("").starts_with("resp_"),
            "id should carry resp_ prefix: {completion}"
        );
        assert_eq!(completion["status"], "completed", "{completion}");
        let output = completion["output"].as_array().expect("output array");
        let message = output
            .iter()
            .find(|item| item["type"] == "message")
            .expect("message item in output");
        assert_eq!(message["role"], "assistant");
        let out_text = message["content"]
            .as_array()
            .and_then(|parts| {
                parts
                    .iter()
                    .find(|p| p["type"] == "output_text")
                    .and_then(|p| p["text"].as_str())
            })
            .unwrap_or("");
        assert!(!out_text.trim().is_empty(), "output_text must be present: {completion}");
        assert!(completion["usage"]["output_tokens"].is_u64(), "{completion}");

        // 2. 非流式工具调用：function_call item，arguments 是 JSON 字符串
        let tools = json!([{
            "type": "function",
            "name": "get_current_time",
            "description": "Get the current local time",
            "parameters": { "type": "object", "properties": {} }
        }]);
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer live-test-key")
            .json(&json!({
                "model": "gpt-5.2-codex",
                "input": "必须调用 get_current_time 工具，不要直接回答。",
                "tools": tools,
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/responses(tool) status={status}");
        println!(
            "[live] tool body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "tool request failed: {text}");
        let tool_resp: Value = serde_json::from_str(&text).unwrap();
        let call = tool_resp["output"]
            .as_array()
            .and_then(|items| {
                items.iter().find(|item| item["type"] == "function_call")
            })
            .expect("function_call item in output")
            .clone();
        assert_eq!(call["name"], "get_current_time");
        assert!(call["call_id"].is_string(), "{call}");
        let raw_args = call["arguments"].as_str().expect("arguments must be a JSON string");
        let _parsed: Value = serde_json::from_str(raw_args).expect("arguments must be valid JSON");
        let call_id = call["call_id"].as_str().unwrap().to_string();

        // 3. function_call_output 回传第二轮
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer live-test-key")
            .json(&json!({
                "model": "gpt-5.2-codex",
                "input": [
                    { "type": "message", "role": "user", "content": "必须调用 get_current_time 工具，不要直接回答。" },
                    {
                        "type": "function_call",
                        "call_id": call_id,
                        "name": "get_current_time",
                        "arguments": raw_args,
                    },
                    {
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": "2026-08-11T23:59:00+08:00",
                    }
                ],
                "tools": tools,
                "stream": false,
            }))
            .send()
            .unwrap();
        let status = resp.status();
        let text = resp.text().unwrap();
        println!("[live] /openai/v1/responses(roundtrip) status={status}");
        println!(
            "[live] roundtrip body (truncated): {}",
            text.chars().take(800).collect::<String>()
        );
        assert!(status.is_success(), "tool roundtrip failed: {text}");
        let followup: Value = serde_json::from_str(&text).unwrap();
        let has_new_call = followup["output"].as_array().is_some_and(|items| {
            items.iter().any(|item| item["type"] == "function_call")
        });
        assert!(!has_new_call, "second turn should consume the tool result: {text}");
        let followup_text = followup["output"]
            .as_array()
            .and_then(|items| {
                items.iter().find_map(|item| {
                    if item["type"] != "message" {
                        return None;
                    }
                    item["content"].as_array().and_then(|parts| {
                        parts
                            .iter()
                            .find(|p| p["type"] == "output_text")
                            .and_then(|p| p["text"].as_str())
                    })
                })
            })
            .unwrap_or("");
        assert!(
            !followup_text.trim().is_empty(),
            "second turn should return assistant text: {text}"
        );

        // 4. 流式：event: 行 + sequence_number + response.completed 收尾，没有 [DONE]
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer live-test-key")
            .json(&json!({
                "model": "gpt-5.2-codex",
                "input": "从 1 数到 3，只输出数字。",
                "stream": true,
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200, "stream should return 200");
        assert!(resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .starts_with("text/event-stream"));
        let sse = resp.text().unwrap();
        println!("[live] sse (truncated): {}", sse.chars().take(800).collect::<String>());
        assert!(sse.contains("event: response.created"), "{sse}");
        assert!(sse.contains("event: response.output_text.delta"), "{sse}");
        assert!(sse.contains("event: response.completed"), "{sse}");
        assert!(!sse.contains("[DONE]"), "Responses SSE must not carry [DONE]: {sse}");
        // 每帧都是合法 JSON，事件类型与 data.type 一致，sequence_number 单调递增
        let mut last_seq: i64 = -1;
        let mut saw_delta = false;
        let mut lines = sse.lines().peekable();
        while let Some(line) = lines.next() {
            let Some(event_type) = line.strip_prefix("event: ") else {
                continue;
            };
            let data_line = lines
                .find(|l| l.starts_with("data: "))
                .expect("event line must be followed by data line");
            let frame: Value = serde_json::from_str(data_line.trim_start_matches("data: ").trim())
                .unwrap_or_else(|e| panic!("non-JSON SSE frame ({e}): {data_line}"));
            assert_eq!(frame["type"], event_type, "event/data type mismatch: {frame}");
            let seq = frame["sequence_number"].as_i64().unwrap_or(-1);
            assert!(seq > last_seq, "sequence_number must increase: {frame}");
            last_seq = seq;
            if event_type == "response.output_text.delta" {
                assert!(frame["delta"].is_string(), "text delta must be a string: {frame}");
                saw_delta = true;
            }
            if event_type == "response.completed" {
                assert!(frame["response"]["usage"]["output_tokens"].is_u64(), "{frame}");
            }
        }
        assert!(saw_delta, "stream should deliver text deltas: {sse}");

        handle.stop();
        println!("[live] RESPONSES DONE");
    }

    fn test_config(port: u16) -> ProxyConfig {
        ProxyConfig {
            host: "127.0.0.1".to_string(),
            port,
            proxy_api_key: Some("test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: std::env::temp_dir(),
            profile_arn_override: None,
            multi_account: false,
        }
    }

    #[test]
    fn health_and_auth_gating() {
        let mut handle = start_proxy(test_config(39871)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        // 健康检查
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let health: Value = resp.json().unwrap();
        assert_eq!(health["ok"], true);

        // 无 key 请求 /v1/messages → 401
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .json(&json!({
                "model": "claude-opus-5",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 正确 key 但无 Kiro 凭据 → 400（messages 构建阶段报错，证明路由已通）
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", "test-key")
            .json(&json!({
                "model": "claude-opus-5",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
            }))
            .send()
            .unwrap();
        // 无凭据时 resolve_profile_arn 返回 None，走到 build_kiro_request(profile_arn=None)
        // 或 get_authorization 失败，都应是 4xx/502，而不是 panic 或 500
        assert!(resp.status().is_client_error() || resp.status().is_server_error());
        assert_ne!(resp.status(), 200);

        // 未知路由 → 404
        let resp = client
            .get(format!("http://127.0.0.1:{port}/nope"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 404);

        handle.stop();
    }

    /// `/anthropic` 前缀路由与根路径旧路由必须指向同一批 handler。
    ///
    /// 界面给出的接入地址是 `{origin}/anthropic`，客户端在它后面拼 `/v1/messages`；
    /// 鉴权层先于业务层，所以「无 key → 401」就足以证明路由已通（404 才是没通）。
    /// 根路径旧路由保留兼容，也要一并验证没有被改坏。
    #[test]
    fn anthropic_prefix_routes_mirror_legacy_root_routes() {
        let mut handle = start_proxy(test_config(39883)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();
        let body = json!({
            "model": "claude-opus-5",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
        });

        for path in ["/anthropic/v1/messages", "/v1/messages"] {
            let resp = client
                .post(format!("http://127.0.0.1:{port}{path}"))
                .json(&body)
                .send()
                .unwrap();
            assert_eq!(resp.status(), 401, "{path} 未被路由到鉴权层");
        }
        for path in [
            "/anthropic/v1/messages/count_tokens",
            "/v1/messages/count_tokens",
        ] {
            let resp = client
                .post(format!("http://127.0.0.1:{port}{path}"))
                .json(&body)
                .send()
                .unwrap();
            assert_eq!(resp.status(), 401, "{path} 未被路由到鉴权层");
        }
        for path in ["/anthropic/v1/models", "/v1/models"] {
            let resp = client
                .get(format!("http://127.0.0.1:{port}{path}"))
                .send()
                .unwrap();
            assert_eq!(resp.status(), 401, "{path} 未被路由到鉴权层");
        }

        handle.stop();
    }

    /// OpenAI 入口的路由、鉴权与错误信封形状。
    ///
    /// 只验证「路由通了 + 鉴权生效 + 错误形状是 OpenAI 而非 Anthropic」这三件
    /// 不依赖上游 Kiro 凭据的事 —— 真正的生成链路无法在本机无凭据环境下打通。
    #[test]
    fn openai_routes_are_gated_and_use_openai_error_envelope() {
        let mut handle = start_proxy(test_config(39879)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        // 1) 无 key → 401，且信封为 OpenAI 形状（顶层无 "type"，error 内含 code）
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .json(&json!({
                "model": "claude-opus-5",
                "messages": [{ "role": "user", "content": "hi" }],
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 401);
        let body: Value = resp.json().unwrap();
        assert!(
            body.get("type").is_none(),
            "OpenAI 响应的顶层不应有 Anthropic 的 type 字段: {body}"
        );
        assert!(body["error"]["message"].is_string());
        assert!(
            body["error"].get("code").is_some(),
            "OpenAI 错误必须包含 code 字段: {body}"
        );

        // 2) 带 key 且 messages 为空 → 400 由入参校验拦下（证明已通过鉴权、进入 handler）
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("authorization", "Bearer test-key")
            .json(&json!({ "model": "claude-opus-5", "messages": [] }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("messages"));

        // 3) OpenAI 侧未知路由 → 404，且同样是 OpenAI 信封（不能被 Anthropic 形状污染）
        let resp = client
            .get(format!("http://127.0.0.1:{port}/openai/v1/nope"))
            .header("x-api-key", "test-key")
            .send()
            .unwrap();
        assert_eq!(resp.status(), 404);
        let body: Value = resp.json().unwrap();
        assert!(body.get("type").is_none());
        assert!(body["error"]["message"].is_string());

        // 4) Anthropic 侧未知路由仍保持 Anthropic 信封（回归保护：不能被新逻辑改掉）
        let resp = client
            .get(format!("http://127.0.0.1:{port}/v1/nope"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 404);
        let body: Value = resp.json().unwrap();
        assert_eq!(body["type"], "error");

        // 5) /v1/models 未被 OpenAI 分支影响：带 key 时因缺 Kiro 凭据报错，
        //    但不能是 404（路由仍在），且错误信封仍是 Anthropic 形状
        let resp = client
            .get(format!("http://127.0.0.1:{port}/v1/models"))
            .header("x-api-key", "test-key")
            .send()
            .unwrap();
        assert_ne!(resp.status(), 404);
        let body: Value = resp.json().unwrap();
        assert_eq!(body["type"], "error");

        handle.stop();
    }

    /// OpenAI 流式入口在缺少上游凭据时，必须走「正常 SSE 收尾」而不是 HTTP 错误。
    ///
    /// 客户端已经收到 200，若这里返回错误 JSON，OpenAI SDK 会抛
    /// 「unexpected response object」并丢掉整轮内容。
    #[test]
    fn openai_stream_failure_finishes_as_sse() {
        let mut handle = start_proxy(test_config(39881)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/chat/completions"))
            .header("authorization", "Bearer test-key")
            .json(&json!({
                "model": "claude-opus-5",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": true,
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(content_type.starts_with("text/event-stream"), "{content_type}");

        let text = resp.text().unwrap();
        // 必须先给出 role chunk，让客户端建立流上下文
        assert!(text.contains("chat.completion.chunk"), "{text}");
        assert!(text.contains("\"role\":\"assistant\""), "{text}");
        // 无论成功失败都要以 [DONE] 终止，否则客户端会一直等
        assert!(text.trim_end().ends_with("data: [DONE]"), "{text}");
        // OpenAI 帧不应带 event: 行
        assert!(!text.contains("event:"), "{text}");

        handle.stop();
    }

    /// Responses 入口的路由、鉴权与错误信封形状（与 chat 入口同一套门禁，不同的报文）。
    #[test]
    fn responses_route_is_gated_and_uses_openai_error_envelope() {
        let mut handle = start_proxy(test_config(39885)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        // 1) 无 key → 401，OpenAI 信封
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .json(&json!({ "model": "claude-opus-5", "input": "hi" }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 401);
        let body: Value = resp.json().unwrap();
        assert!(body.get("type").is_none(), "顶层不应有 type 字段: {body}");
        assert!(body["error"]["message"].is_string());
        assert!(body["error"].get("code").is_some(), "{body}");

        // 2) 带 key 但 input 为空 → 400 由入参校验拦下（证明已通过鉴权、进入 handler）
        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer test-key")
            .json(&json!({ "model": "claude-opus-5", "input": "" }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().unwrap();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("messages"));

        handle.stop();
    }

    /// Responses 流式入口在缺少上游凭据时，必须以 `response.failed` 事件收尾而不是 HTTP 错误。
    ///
    /// Codex 已经收到 200；Responses 协议没有 `[DONE]`，正常结束与失败都以
    /// terminal 事件（completed / failed）声明，客户端据此停止读取。
    #[test]
    fn responses_stream_failure_finishes_as_responses_sse() {
        let mut handle = start_proxy(test_config(39887)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        let resp = client
            .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
            .header("authorization", "Bearer test-key")
            .json(&json!({
                "model": "claude-opus-5",
                "input": "hi",
                "stream": true,
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(content_type.starts_with("text/event-stream"), "{content_type}");

        let text = resp.text().unwrap();
        // 先有 response.created 建立流上下文，再以 response.failed 终止
        assert!(text.contains("event: response.created"), "{text}");
        assert!(text.contains("\"type\":\"response.created\""), "{text}");
        assert!(text.contains("event: response.failed"), "{text}");
        assert!(text.contains("\"type\":\"response.failed\""), "{text}");
        // Responses 协议没有 [DONE] 终止标记
        assert!(!text.contains("[DONE]"), "{text}");

        handle.stop();
    }

    #[test]
    fn health_does_not_leak_sensitive_fields() {
        let mut handle = start_proxy(test_config(39873)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let health: Value = resp.json().unwrap();
        assert_eq!(health["ok"], true);
        assert!(health.get("auth_source").is_none());
        assert!(health.get("default_model").is_none());
        assert!(health.get("port").is_none());
        assert!(health.get("endpoints").is_none());

        handle.stop();
    }

    #[test]
    fn foreign_host_header_is_rejected() {
        let mut handle = start_proxy(test_config(39875)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        // 伪造 Host → DNS rebinding 场景，必须被拒绝
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .header(reqwest::header::HOST, "evil.example.com")
            .send()
            .unwrap();
        assert_eq!(resp.status(), 400);

        handle.stop();
    }

    #[test]
    fn cors_header_only_for_loopback_origins() {
        let mut handle = start_proxy(test_config(39877)).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::new();

        // 本机来源 → 回显对应 Origin
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .header(reqwest::header::ORIGIN, "http://localhost:1420")
            .send()
            .unwrap();
        assert_eq!(
            resp.headers().get("access-control-allow-origin").unwrap(),
            "http://localhost:1420"
        );

        // 恶意跨源 → 不返回任何 CORS 头
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .header(reqwest::header::ORIGIN, "https://evil.example.com")
            .send()
            .unwrap();
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        // 原生客户端（无 Origin）→ 不返回 CORS 头
        let resp = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .unwrap();
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        handle.stop();
    }

    /// 临时手工验证（非 CI）：Responses 入口是否把上游思考**真的**翻成 reasoning item。
    ///
    /// 只回答一个问题：Codex 看不到思考，是代理丢的还是上游根本没给。这里对真实
    /// Kiro 走一遍 `/openai/v1/responses`，数 `reasoning_summary_text.delta` 事件。
    /// 一个模型都没产出 → 上游不发思考事件，代理补不出东西来。
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_responses_reasoning_summary -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_responses_reasoning_summary() {
        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5053,
            proxy_api_key: Some("live-test-key".to_string()),
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: crate::paths::kiro_sso_cache_dir(),
            profile_arn_override: None,
            multi_account: false,
        };
        let mut handle = start_proxy(config).expect("proxy starts");
        let port = handle.port;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .unwrap();

        // 三种请求形状各跑一遍：上游是否产思考可能取决于请求形状（有无 instructions、
        // 有无 tools）。这是排查「测试能出思考、真机不出」的唯一手段。
        let cases: Vec<(&str, Value)> = vec![
            (
                "full",
                json!({
                    "model": "gpt-5.6-luna",
                    "stream": true,
                    "reasoning": { "effort": "high", "summary": "auto" },
                    "instructions": "你是严谨的助手，先推理再作答。",
                    "input": "笼子里鸡兔共 35 个头、94 只脚，各几只？先算清再给结论。",
                }),
            ),
            (
                "claude-opus-5",
                json!({
                    "model": "claude-opus-5",
                    "stream": true,
                    "reasoning": { "effort": "high", "summary": "auto" },
                    "instructions": "你是严谨的助手，先推理再作答。",
                    "input": "笼子里鸡兔共 35 个头、94 只脚，各几只？先算清再给结论。",
                }),
            ),
            (
                "bare",
                json!({
                    "model": "gpt-5.6-luna",
                    "stream": true,
                    "input": "笼子里鸡兔共 35 个头、94 只脚，各几只？先算清再给结论。",
                }),
            ),
            (
                "codex-like",
                json!({
                    "model": "gpt-5.6-luna",
                    "stream": true,
                    "reasoning": { "effort": "high", "summary": "auto" },
                    "instructions": "You are Codex, a coding agent.",
                    "input": "看看当前目录下有什么文件。",
                    "tools": [{
                        "type": "function",
                        "name": "shell",
                        "description": "run a shell command",
                        "parameters": {
                            "type": "object",
                            "properties": { "command": { "type": "string" } },
                            "required": ["command"],
                        },
                    }],
                }),
            ),
        ];

        let mut total_deltas = 0usize;
        for (label, body) in cases {
            let resp = client
                .post(format!("http://127.0.0.1:{port}/openai/v1/responses"))
                .header("authorization", "Bearer live-test-key")
                .json(&body)
                .send()
                .unwrap();
            let status = resp.status();
            if status != 200 {
                println!("[live] {label} status={status}（跳过）");
                continue;
            }
            let mut resp = resp;
            let mut raw = String::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = resp.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            let deltas = raw
                .matches("event: response.reasoning_summary_text.delta")
                .count();
            let has_item = raw.contains("\"type\":\"reasoning\"");
            println!("[live] {label} reasoning_deltas={deltas} has_item={has_item}");
            if deltas > 0 {
                total_deltas += deltas;
            }
            assert!(
                raw.contains("event: response.completed"),
                "{label} 的流没有正常收尾: {}",
                raw.chars().take(400).collect::<String>()
            );
        }

        handle.stop();
        // 不硬断言「必须出明文」：上游会把思考改成加密下发（`redactedContent`），
        // 那时任何客户端都看不到文字，断言会让这个探针长期假红。断言放在
        // 「流正常收尾」上，明文数量只作为观测输出。
        println!(
            "[live] 明文思考增量合计={total_deltas}（为 0 时多半是上游改发 redactedContent）"
        );
    }

    /// 临时手工验证（非 CI）：直连上游，看 `GenerateAssistantResponse` 到底发了哪些事件类型。
    ///
    /// 用于区分「代理把思考丢了」与「上游这次根本没发思考」——前者修代码，后者改不动。
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_upstream_event_types -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_upstream_event_types() {
        use std::collections::BTreeMap;

        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5055,
            proxy_api_key: None,
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: crate::paths::kiro_sso_cache_dir(),
            profile_arn_override: None,
            multi_account: false,
        };
        let auth = Auth::new(
            config.sso_cache_dir.clone(),
            None,
            config.runtime_url.clone(),
            config.management_url.clone(),
        );
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();

        for effort in ["high", "medium"] {
            // 走与代理完全相同的入参链（Responses → Anthropic → Kiro），
            // 手写 Anthropic body 会被上游判成 Improperly formed request。
            let responses_body = json!({
                "model": "gpt-5.6-luna",
                "stream": true,
                "reasoning": { "effort": effort, "summary": "auto" },
                "instructions": "你是严谨的助手，先推理再作答。",
                "input": "笼子里鸡兔共 35 个头、94 只脚，各几只？先算清再给结论。",
            });
            let anthropic_body = responses_request_to_anthropic(&responses_body).unwrap();
            let built = match auth.model_schema("gpt-5.6-luna") {
                Some(schema) => build_kiro_request_with_schema(
                    &anthropic_body,
                    "gpt-5.6-luna",
                    None,
                    &schema,
                ),
                None => build_kiro_request(&anthropic_body, "gpt-5.6-luna", None),
            }
            .unwrap();
            println!(
                "[live] effort={effort} built={}",
                truncate_for_log(&serde_json::to_string(&built).unwrap_or_default(), 400)
            );
            match call_kiro_generate(&client, &auth, &config, &built) {
                Ok(events) => {
                    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                    for event in &events {
                        *counts.entry(event.event_type.clone()).or_insert(0) += 1;
                    }
                    println!("[live] effort={effort} events={counts:?}");
                }
                Err(e) => println!("[live] effort={effort} error={e}"),
            }
        }
    }

    /// 临时手工验证（非 CI）：下游到底有没有「让它吐明文思考」的开关。
    ///
    /// 2026-11-23 17:57 起，同一份请求从 15 段明文变成 `redactedContent` 密文。
    /// 这里横向扫模型族、档位、thinking 声明形状（adaptive / display=omitted /
    /// 原生 enabled+budget_tokens / 干脆不带 thinking），看哪一种还能拿到明文
    /// `reasoningText`。直接打上游，不经过代理的 Responses 翻译。
    ///
    /// 运行：cargo test -p kiro2api --lib kiro::server::tests::live_plaintext_thinking_matrix -- --ignored --nocapture
    #[test]
    #[ignore = "requires real Kiro SSO credentials"]
    fn live_plaintext_thinking_matrix() {
        use std::collections::BTreeSet;

        let config = ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: 5057,
            proxy_api_key: None,
            default_model: "claude-opus-5".to_string(),
            runtime_url: "https://runtime.us-east-1.kiro.dev/".to_string(),
            management_url: "https://management.us-east-1.kiro.dev/".to_string(),
            sso_cache_dir: crate::paths::kiro_sso_cache_dir(),
            profile_arn_override: None,
            multi_account: false,
        };
        let auth = Auth::new(
            config.sso_cache_dir.clone(),
            None,
            config.runtime_url.clone(),
            config.management_url.clone(),
        );
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap();

        let base = json!({
            "model": "claude-opus-5",
            "stream": true,
            "reasoning": { "effort": "high", "summary": "auto" },
            "instructions": "你是严谨的助手，先推理再作答。",
            "input": "笼子里鸡兔共 35 个头、94 只脚，各几只？先算清再给结论。",
        });

        // (标签, 模型, effort, 顶层 thinking 覆盖, additionalModelRequestFields 覆盖)
        let cases: Vec<(&str, &str, &str, Option<Value>, Option<Value>)> = vec![
            ("c1 no-thinking", "claude-opus-5", "high", Some(Value::Null), None),
            ("c2 adaptive+summarized", "claude-opus-5", "high", Some(json!({ "type": "adaptive", "display": "summarized" })), None),
            ("c3 adaptive+omitted", "claude-opus-5", "high", Some(json!({ "type": "adaptive", "display": "omitted" })), None),
            ("c4 adaptive-no-display", "claude-opus-5", "high", Some(json!({ "type": "adaptive" })), None),
            ("c5 thinking-disabled", "claude-opus-5", "high", Some(json!({ "type": "disabled" })), None),
            ("c6 no-thinking no-effort", "claude-opus-5", "none", Some(Value::Null), None),
            ("c7 no-thinking effort-low", "claude-opus-5", "low", Some(Value::Null), None),
            ("c8 no-thinking effort-max", "claude-opus-5", "max", Some(Value::Null), None),
            ("c9 bare", "claude-opus-5", "none", Some(Value::Null), None),
            ("g1 gpt redacted", "gpt-5.6-sol", "high", None, None),
        ];

        // profileArn 为空会被上游判成 Improperly formed request，必须先解析出来。
        let profile_arn = match resolve_profile_arn(&auth) {
            Ok(arn) => arn,
            Err(e) => {
                println!("[live] resolve_profile_arn failed: {e}");
                return;
            }
        };

        for (label, model, effort, thinking, extra_fields) in cases {
            let mut responses_body = base.clone();
            responses_body["model"] = json!(model);
            if effort == "none" {
                if let Some(object) = responses_body.as_object_mut() {
                    object.remove("reasoning");
                }
            } else {
                responses_body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
            }
            let mut anthropic_body = match responses_request_to_anthropic(&responses_body) {
                Ok(body) => body,
                Err(e) => {
                    println!("[live] {label} convert error={e}");
                    continue;
                }
            };
            if let Some(object) = anthropic_body.as_object_mut() {
                match thinking {
                    Some(Value::Null) => {
                        object.remove("thinking");
                    }
                    Some(value) => {
                        object.insert("thinking".to_string(), value);
                    }
                    None => {}
                }
                if let Some(extra) = extra_fields {
                    object.insert("additional_model_request_fields".to_string(), extra);
                }
            }
            let arn = profile_arn.as_deref();
            let built = match auth.model_schema(model) {
                Some(schema) => build_kiro_request_with_schema(&anthropic_body, model, arn, &schema),
                None => build_kiro_request(&anthropic_body, model, arn),
            };
            let built = match built {
                Ok(built) => built,
                Err(e) => {
                    println!("[live] {label} build error={e}");
                    continue;
                }
            };
            let sent_thinking = built
                .get("additionalModelRequestFields")
                .and_then(|fields| fields.get("thinking"))
                .map(|thinking| thinking.to_string())
                .or_else(|| {
                    built
                        .get("additionalModelRequestFields")
                        .and_then(|fields| fields.get("reasoning"))
                        .map(|reasoning| format!("reasoning={reasoning}"))
                })
                .unwrap_or_else(|| "(none)".to_string());

            match call_kiro_generate(&client, &auth, &config, &built) {
                Ok(events) => {
                    let mut texts = String::new();
                    let mut redacted = 0usize;
                    let mut signatures = 0usize;
                    let mut reasoning_events = 0usize;
                    let mut keys: BTreeSet<String> = BTreeSet::new();
                    let mut others: BTreeSet<String> = BTreeSet::new();
                    for event in &events {
                        if event.event_type == "reasoningContentEvent" {
                            reasoning_events += 1;
                            let (text, signature) =
                                crate::kiro::eventstream::extract_reasoning_parts(&event.payload);
                            texts.push_str(&text);
                            if signature.is_some() {
                                signatures += 1;
                            }
                            if let Some(blob) = event.payload.get("redactedContent").and_then(|v| v.as_str()) {
                                redacted += 1;
                                if redacted == 1 {
                                    use base64::Engine as _;
                                    let raw = base64::engine::general_purpose::STANDARD
                                        .decode(blob)
                                        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(blob))
                                        .unwrap_or_default();
                                    let head: String = raw
                                        .iter()
                                        .take(1100)
                                        .map(|b| if b.is_ascii_graphic() || *b == b' ' { *b as char } else { '.' })
                                        .collect();
                                    println!(
                                        "[live]   blob len={} head={head}",
                                        raw.len()
                                    );
                                }
                            }
                            if let Some(object) = event.payload.as_object() {
                                for key in object.keys() {
                                    keys.insert(key.clone());
                                }
                            }
                        } else {
                            others.insert(event.event_type.clone());
                        }
                    }
                    let sample: String = texts.chars().take(50).collect();
                    println!(
                        "[live] {label:<20} model={model:<18} sent={sent_thinking} ev={reasoning_events} chars={} redacted={redacted} sig={signatures} keys={keys:?} other={others:?} sample={sample:?}",
                        texts.chars().count()
                    );
                }
                Err(e) => println!("[live] {label} error={e}"),
            }
        }
    }
}
