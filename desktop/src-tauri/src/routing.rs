//! 多账号调度：按使用模式选号 + 会话粘性 + 额度耗尽强制切换。
//!
//! 使用模式（`prefs::usage_mode_pref`，账号页切换）：
//! - **单账号（默认）**：只用优先账号，积分用尽就停止，不切换其它账号；
//! - **顺序轮询**：按账号列表顺序用，第一个用完或不可用才切到下一个；
//! - **积分轮询**：新会话选剩余积分最多的，同一会话保持粘性。
//!
//! 除单账号模式外，同一会话一旦绑定到某个账号就保持粘性，不会因为别的账号
//! 更「优先」而优雅切走；只有该账号积分用尽（上游回配额错误）时，才在**该会话内**
//! 强制切换到下一个可用账号，并更新会话绑定。
//!
//! 账号范围覆盖全部来源（登录 / kiro-cli / 桌面端 / 云池），但不可用与
//! 云池里已标记令牌失效（401）的账号不参与。积分快照来自 `getUsageLimits`，
//! 由后台定时刷新并落盘在 `config.json` 的 `accountUsages`。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tauri::Emitter;
use tiny_http::Request as HttpRequest;

use crate::accounts::{self, RouteCandidate};
use crate::kiro::auth::Auth;
use crate::kiro::service::{KIRO_MANAGEMENT_URL, KIRO_RUNTIME_URL};
use crate::prefs::{self, UsageMode};

/// 会话粘性的过期时间：超过一天没再出现就当新会话。
const SESSION_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// 会话绑定表上限，超过后先清过期，仍超限则按最久未用淘汰。
const MAX_SESSIONS: usize = 4096;
/// 后台刷新全部账号积分的间隔。
const USAGE_REFRESH_INTERVAL_SECS: u64 = 5 * 60;

/// 一次路由的结果：账号 id + 对应凭据目录的认证器。
#[derive(Clone)]
pub(crate) struct RoutedAccount {
    pub id: String,
    pub auth: Arc<Auth>,
}

#[derive(Debug, Clone)]
struct SessionBinding {
    account_id: String,
    created_ms: i64,
    last_used_ms: i64,
}

struct RouterState {
    auths: HashMap<String, Arc<Auth>>,
    sessions: HashMap<String, SessionBinding>,
}

/// 多账号调度器。挂在正在运行的代理上，随代理生命周期存在。
pub(crate) struct AccountRouter {
    /// false = 单账号模式（测试或只有环境变量凭据）：永远走 fallback_auth，不做多账号切换。
    multi: bool,
    profile_arn_override: Option<String>,
    runtime_url: String,
    management_url: String,
    fallback_auth: Arc<Auth>,
    state: Mutex<RouterState>,
}

impl AccountRouter {
    pub(crate) fn new(
        multi: bool,
        fallback_dir: PathBuf,
        profile_arn_override: Option<String>,
        runtime_url: String,
        management_url: String,
    ) -> Self {
        let fallback_auth = Arc::new(Auth::new(
            fallback_dir.clone(),
            profile_arn_override.clone(),
            runtime_url.clone(),
            management_url.clone(),
        ));
        Self {
            multi,
            profile_arn_override,
            runtime_url,
            management_url,
            fallback_auth,
            state: Mutex::new(RouterState {
                auths: HashMap::new(),
                sessions: HashMap::new(),
            }),
        }
    }

    /// 非生成路径（模型列表 / 健康检查 / 单账号模式）使用的认证器。
    pub(crate) fn default_auth(&self) -> Arc<Auth> {
        Arc::clone(&self.fallback_auth)
    }

    /// 为一个请求选账号：已有会话且绑定账号仍可用 → 保持粘性（优雅切换只发生在新会话）；
    /// 否则（新会话 / 绑定失效 / 绑定账号额度耗尽）按剩余积分从高到低选。
    pub(crate) fn route_request(&self, session_key: &str) -> Result<RoutedAccount, String> {
        // 环境变量凭据优先于所有磁盘账号（Auth 内部也是先读环境变量），
        // 此时按账号排序/切换没有意义，统一走 fallback_auth。
        if !self.multi || Auth::env_authorization_available() {
            return Ok(RoutedAccount {
                id: "default".to_string(),
                auth: Arc::clone(&self.fallback_auth),
            });
        }
        let now = now_ms();
        let mode = prefs::usage_mode_pref();
        let candidates = accounts::route_candidates();
        let usages = prefs::account_usages();
        let mut state = self
            .state
            .lock()
            .map_err(|_| "账号调度锁已损坏，请重启应用".to_string())?;
        cleanup_sessions(&mut state.sessions, now);

        // 单账号模式：只认优先账号，不因会话粘性换号，也不看其它账号积分。
        if mode == UsageMode::Single {
            let Some(candidate) = candidates.iter().find(|candidate| candidate.preferred) else {
                return Err(no_account_message(&candidates, &usages, now));
            };
            if !candidate.usable {
                return Err("当前优先账号不可用，单账号模式不会切换到其它账号".to_string());
            }
            if !is_eligible(usages.get(&candidate.id), now) {
                return Err("当前优先账号积分已用尽，单账号模式不会切换到其它账号".to_string());
            }
            let id = candidate.id.clone();
            let auth = self.auth_for(&mut state, &id)?;
            bind_session(&mut state.sessions, session_key, &id, now);
            return Ok(RoutedAccount { id, auth });
        }

        // 会话粘性：绑定账号仍然可用且没被判定耗尽时，不因为别的账号更「优先」就切走。
        if let Some(binding) = state.sessions.get_mut(session_key) {
            if candidates.iter().any(|candidate| {
                candidate.id == binding.account_id
                    && candidate.usable
                    && is_eligible(usages.get(&candidate.id), now)
            }) {
                binding.last_used_ms = now;
                let id = binding.account_id.clone();
                let auth = self.auth_for(&mut state, &id)?;
                return Ok(RoutedAccount { id, auth });
            }
        }

        // 新会话 / 强制重选：按模式选号。
        let Some(chosen) = pick_account(mode, &candidates, &usages, now, &HashSet::new()) else {
            return Err(no_account_message(&candidates, &usages, now));
        };
        let auth = self.auth_for(&mut state, &chosen)?;
        bind_session(&mut state.sessions, session_key, &chosen, now);
        Ok(RoutedAccount { id: chosen, auth })
    }

    /// 请求被上游判定「积分用尽」后调用：把当前账号标记耗尽（落盘，重启也记得），
    /// 并在同一会话内强制切换到剩余积分最多的下一个可用账号。
    pub(crate) fn failover(
        &self,
        session_key: &str,
        failed_id: &str,
        tried: &mut Vec<String>,
    ) -> Result<RoutedAccount, String> {
        if !self.multi || Auth::env_authorization_available() {
            return Err("当前账号积分已用尽，且没有其它可用账号".to_string());
        }
        if !tried.iter().any(|id| id == failed_id) {
            tried.push(failed_id.to_string());
        }
        if let Err(error) = prefs::mark_account_exhausted(failed_id, true) {
            eprintln!("[routing] 写入账号耗尽标记失败（{failed_id}）：{error}");
        }
        let mode = prefs::usage_mode_pref();
        // 单账号模式：用完即停，不切其它账号。
        if mode == UsageMode::Single {
            crate::diag::log(&format!(
                "[routing] 账号 {failed_id} 积分用尽，单账号模式停止（会话 {session_key}）"
            ));
            return Err("当前优先账号积分已用尽，单账号模式不会切换到其它账号".to_string());
        }
        crate::diag::log(&format!(
            "[routing] 账号 {failed_id} 积分用尽，会话 {session_key} 尝试切换"
        ));
        let now = now_ms();
        let candidates = accounts::route_candidates();
        let usages = prefs::account_usages();
        let excluded: HashSet<String> = tried.iter().cloned().collect();
        let mut state = self
            .state
            .lock()
            .map_err(|_| "账号调度锁已损坏，请重启应用".to_string())?;
        cleanup_sessions(&mut state.sessions, now);

        let Some(chosen) = pick_account(mode, &candidates, &usages, now, &excluded) else {
            return Err("所有可用账号的积分都已用尽，请等待额度重置或添加账号".to_string());
        };
        let auth = self.auth_for(&mut state, &chosen)?;
        bind_session(&mut state.sessions, session_key, &chosen, now);
        crate::diag::log(&format!(
            "[routing] 会话 {session_key} 已强制切换到账号 {chosen}"
        ));
        Ok(RoutedAccount { id: chosen, auth })
    }

    fn auth_for(&self, state: &mut RouterState, id: &str) -> Result<Arc<Auth>, String> {
        if let Some(auth) = state.auths.get(id) {
            return Ok(Arc::clone(auth));
        }
        let dir = accounts::materialize_account(id)?;
        let auth = Arc::new(Auth::new(
            dir,
            self.profile_arn_override.clone(),
            self.runtime_url.clone(),
            self.management_url.clone(),
        ));
        state.auths.insert(id.to_string(), Arc::clone(&auth));
        Ok(auth)
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn cleanup_sessions(sessions: &mut HashMap<String, SessionBinding>, now: i64) {
    sessions.retain(|_, binding| now - binding.last_used_ms <= SESSION_TTL_MS);
    if sessions.len() <= MAX_SESSIONS {
        return;
    }
    let mut entries: Vec<(String, i64)> = sessions
        .iter()
        .map(|(key, binding)| (key.clone(), binding.last_used_ms))
        .collect();
    entries.sort_by_key(|(_, last_used)| *last_used);
    let remove_count = sessions.len().saturating_sub(MAX_SESSIONS);
    for (key, _) in entries.into_iter().take(remove_count) {
        sessions.remove(&key);
    }
}

fn bind_session(
    sessions: &mut HashMap<String, SessionBinding>,
    session_key: &str,
    account_id: &str,
    now: i64,
) {
    let created_ms = sessions
        .get(session_key)
        .map(|binding| binding.created_ms)
        .unwrap_or(now);
    sessions.insert(
        session_key.to_string(),
        SessionBinding {
            account_id: account_id.to_string(),
            created_ms,
            last_used_ms: now,
        },
    );
}

/// 某个账号此刻还能不能被选中：没被标耗尽；若有额度快照，剩余必须大于 0。
fn is_eligible(usage: Option<&prefs::AccountUsage>, now: i64) -> bool {
    let Some(usage) = usage else {
        // 还没查到积分：可用（后台会补快照），排序时排在已知积分之后
        return true;
    };
    if usage.exhausted && !reset_passed(usage, now) {
        return false;
    }
    if reset_passed(usage, now) {
        return true;
    }
    if usage.info.usage_limit > 0.0 {
        return usage.info.remaining > 0.0;
    }
    true
}

fn reset_passed(usage: &prefs::AccountUsage, now: i64) -> bool {
    usage
        .info
        .next_reset_at
        .as_deref()
        .and_then(crate::kiro::auth::parse_expiry_ms)
        .is_some_and(|reset_ms| reset_ms <= now)
}

/// 有效剩余积分：已过重置时刻就视为未知（下一轮额度刷新会带回新周期）。
fn effective_remaining(usage: Option<&prefs::AccountUsage>, now: i64) -> Option<f64> {
    let usage = usage?;
    if reset_passed(usage, now) {
        return None;
    }
    if usage.info.usage_limit > 0.0 {
        Some(usage.info.remaining)
    } else {
        None
    }
}

/// 按「剩余积分从高到低」排序可用候选（纯函数，便于单测）。
///
/// - 不可用 / 已耗尽 / 剩余为 0 / 被排除的候选剔除；
/// - 已知积分排在未知积分之前；同分时手动优先账号在前，再按扫描顺序；
/// - 返回的是账号 id 列表。
pub(crate) fn rank_candidates(
    candidates: &[RouteCandidate],
    usages: &HashMap<String, prefs::AccountUsage>,
    now: i64,
    excluded: &HashSet<String>,
) -> Vec<String> {
    let mut scored: Vec<(usize, &RouteCandidate, Option<f64>)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.usable && !excluded.contains(&candidate.id))
        .filter(|(_, candidate)| is_eligible(usages.get(&candidate.id), now))
        .map(|(index, candidate)| {
            (
                index,
                candidate,
                effective_remaining(usages.get(&candidate.id), now),
            )
        })
        .collect();
    scored.sort_by(|left, right| {
        credit_order(left.2, right.2)
            .then_with(|| right.1.preferred.cmp(&left.1.preferred))
            .then_with(|| left.0.cmp(&right.0))
    });
    scored
        .into_iter()
        .map(|(_, candidate, _)| candidate.id.clone())
        .collect()
}

fn credit_order(left: Option<f64>, right: Option<f64>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(a), Some(b)) => b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

pub(crate) fn choose_best(
    candidates: &[RouteCandidate],
    usages: &HashMap<String, prefs::AccountUsage>,
    now: i64,
    excluded: &HashSet<String>,
) -> Option<String> {
    rank_candidates(candidates, usages, now, excluded)
        .into_iter()
        .next()
}

/// 按使用模式选号（纯函数，便于单测）。
///
/// - `Single`：只返回优先账号（须可用、未耗尽、未被排除），否则 `None`；
/// - `Sequential`：按候选顺序（= 账号列表顺序）取第一个可用、未耗尽、未被排除的；
/// - `Credit`：剩余积分从高到低（`rank_candidates` 的排序）。
pub(crate) fn pick_account(
    mode: UsageMode,
    candidates: &[RouteCandidate],
    usages: &HashMap<String, prefs::AccountUsage>,
    now: i64,
    excluded: &HashSet<String>,
) -> Option<String> {
    match mode {
        UsageMode::Single => candidates
            .iter()
            .find(|candidate| {
                candidate.preferred
                    && candidate.usable
                    && !excluded.contains(&candidate.id)
                    && is_eligible(usages.get(&candidate.id), now)
            })
            .map(|candidate| candidate.id.clone()),
        UsageMode::Sequential => candidates
            .iter()
            .find(|candidate| {
                candidate.usable
                    && !excluded.contains(&candidate.id)
                    && is_eligible(usages.get(&candidate.id), now)
            })
            .map(|candidate| candidate.id.clone()),
        UsageMode::Credit => choose_best(candidates, usages, now, excluded),
    }
}

fn no_account_message(
    candidates: &[RouteCandidate],
    usages: &HashMap<String, prefs::AccountUsage>,
    now: i64,
) -> String {
    let usable: Vec<&RouteCandidate> = candidates.iter().filter(|c| c.usable).collect();
    if usable.is_empty() {
        return "没有可用的 Kiro 账号：请先到「账号」分区登录，或检查凭据是否已失效".to_string();
    }
    let all_quota_out = usable
        .iter()
        .all(|candidate| !is_eligible(usages.get(&candidate.id), now));
    if all_quota_out {
        "所有可用账号的积分都已用尽，请等待额度重置或添加账号".to_string()
    } else {
        "没有可路由的可用账号，请稍后重试".to_string()
    }
}

// ── 上游错误分类：积分/额度耗尽 ─────────────────────────────────────────

/// 上游错误是否属于「账号积分/额度不足」，用于触发同会话强制切换。
///
/// 覆盖 Kiro 各通道的常见形态：
/// - HTTP 402（配额/超额计费拒绝）；
/// - HTTP 429（限流或配额用尽，切换账号即可继续）；
/// - 400/403 但错误体带 `ServiceQuotaExceededException` /
///   `MONTHLY_REQUEST_COUNT` / `You have reached the limit` / quota 等字样；
/// - 明确提到 credits / usage limit 的错误体。
pub(crate) fn is_quota_exhausted(status: u16, body_text: &str) -> bool {
    if status == 402 || status == 429 {
        return true;
    }
    let lower = body_text.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    const HINTS: &[&str] = &[
        "monthly_request_count",
        "servicequotaexceeded",
        "quota",
        "usage limit",
        "usage_limit",
        "credit",
        "overage",
        "reached the limit",
        "insufficient",
        "exhausted",
        "limit exceeded",
    ];
    HINTS.iter().any(|hint| lower.contains(hint))
}

// ── 会话标识提取 ────────────────────────────────────────────────────────

/// 从请求头 / 请求体提取会话标识；没有显式标识时退回到「首条用户消息指纹」。
///
/// 显式标识支持：
/// - 请求头：`x-session-id` / `x-conversation-id` / `x-claude-code-session-id` /
///   `anthropic-session-id` / `session-id` / `x-thread-id` 等；
/// - Claude Code：`metadata.user_id` 形如 `user_..._session_<uuid>`，取 `session_` 之后；
/// - Codex / Responses：`prompt_cache_key`、`metadata.conversation_id`；
/// - 通用：顶层 `session_id` / `conversation_id` / `thread_id`。
///
/// 兜底指纹取「第一条 user 消息」的文本：同一会话续写会不断重发历史，首条消息稳定；
/// 新会话换了提示词，指纹随之变化，从而触发「新会话优雅切换」。
pub(crate) fn session_key(request: &HttpRequest, body: &Value) -> String {
    if let Some(explicit) = explicit_session_key(request, body) {
        return format!("s:{explicit}");
    }
    let fingerprint = fallback_session_fingerprint(body);
    format!("auto:{fingerprint}")
}

fn explicit_session_key(request: &HttpRequest, body: &Value) -> Option<String> {
    const HEADERS: &[&str] = &[
        "x-session-id",
        "x-conversation-id",
        "x-claude-code-session-id",
        "anthropic-session-id",
        "x-codex-session-id",
        "session-id",
        "session_id",
        "x-thread-id",
    ];
    for name in HEADERS {
        if let Some(header) = request
            .headers()
            .iter()
            .find(|header| header.field.equiv(name))
        {
            let value = header.value.as_str().trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    if let Some(metadata) = body.get("metadata") {
        for key in [
            "session_id",
            "sessionId",
            "conversation_id",
            "conversationId",
            "thread_id",
            "threadId",
        ] {
            if let Some(value) = metadata.get(key).and_then(Value::as_str) {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
        if let Some(user_id) = metadata.get("user_id").and_then(Value::as_str) {
            let trimmed = user_id.trim();
            if !trimmed.is_empty() {
                // Claude Code 的 user_id = user_<hash>_account_<id>_session_<uuid>
                if let Some(index) = trimmed.rfind("session_") {
                    let tail = &trimmed[index + "session_".len()..];
                    if !tail.is_empty() {
                        return Some(tail.to_string());
                    }
                }
                return Some(trimmed.to_string());
            }
        }
    }
    for key in [
        "prompt_cache_key",
        "session_id",
        "sessionId",
        "conversation_id",
        "conversationId",
        "thread_id",
        "threadId",
    ] {
        if let Some(value) = body.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    if let Some(conversation) = body.get("conversation").and_then(Value::as_str) {
        let value = conversation.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn fallback_session_fingerprint(body: &Value) -> String {
    let first_user = first_user_text(body);
    let mut hasher = DefaultHasher::new();
    match first_user {
        Some(text) => {
            "user".hash(&mut hasher);
            text.hash(&mut hasher);
        }
        None => {
            "body".hash(&mut hasher);
            body.to_string().hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

fn first_user_text(body: &Value) -> Option<String> {
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            if message.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if let Some(text) = content_text(message.get("content").unwrap_or(&Value::Null)) {
                return Some(text);
            }
        }
    }
    // OpenAI Responses: input 可以是字符串，也可以是 item 数组
    if let Some(input) = body.get("input") {
        if let Some(text) = input.as_str() {
            if !text.trim().is_empty() {
                return Some(text.to_string());
            }
        }
        if let Some(items) = input.as_array() {
            for item in items {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                if role != "user" {
                    continue;
                }
                if let Some(text) = content_text(item.get("content").unwrap_or(item)) {
                    return Some(text);
                }
            }
        }
    }
    // 兼容单条 prompt 字段
    if let Some(prompt) = body.get("prompt").and_then(Value::as_str) {
        if !prompt.trim().is_empty() {
            return Some(prompt.to_string());
        }
    }
    None
}

fn content_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        return None;
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part.as_str() {
            out.push_str(text);
            continue;
        }
        let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "text" | "input_text" | "output_text" | "thinking") {
            continue;
        }
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

// ── 全账号额度刷新 ──────────────────────────────────────────────────────

/// 后台刷新全部可用账号的积分快照，返回成功更新的账号数。
pub(crate) fn refresh_all_account_usages() -> usize {
    let targets = accounts::usage_refresh_targets();
    if targets.is_empty() {
        return 0;
    }
    let updated = AtomicUsize::new(0);
    let queue = Mutex::new(targets.into_iter());
    let workers = 4usize;
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let next = queue.lock().ok().and_then(|mut queue| queue.next());
                let Some((id, dir)) = next else {
                    break;
                };
                let auth = Auth::new(
                    dir,
                    None,
                    KIRO_RUNTIME_URL.to_string(),
                    KIRO_MANAGEMENT_URL.to_string(),
                );
                match auth.get_usage_limits() {
                    Ok(info) => match prefs::store_account_usage(&id, &info) {
                        Ok(_) => {
                            updated.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(error) => {
                            crate::diag::log(&format!(
                                "[usage] 写入账号 {id} 积分快照失败：{error}"
                            ));
                        }
                    },
                    Err(error) => {
                        crate::diag::log(&format!("[usage] 查询账号 {id} 积分失败：{error}"));
                    }
                }
            });
        }
    });
    updated.load(Ordering::Relaxed)
}

/// 启动后台定时刷新：首轮延后一个周期（启动刷新里会立刻查一次），之后每 5 分钟一轮。
pub(crate) fn spawn_usage_refresh_loop() {
    if crate::APP_HANDLE.get().is_none() {
        return;
    }
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(USAGE_REFRESH_INTERVAL_SECS));
        loop {
            let updated = refresh_all_account_usages();
            if updated > 0 {
                if let Some(app) = crate::APP_HANDLE.get() {
                    let _ = app.emit("accounts://refreshed", updated);
                }
            }
            thread::sleep(Duration::from_secs(USAGE_REFRESH_INTERVAL_SECS));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::auth::KiroUsageInfo;

    fn candidate(id: &str, usable: bool, preferred: bool) -> RouteCandidate {
        RouteCandidate {
            id: id.to_string(),
            usable,
            preferred,
        }
    }

    fn usage(remaining: f64, limit: f64, exhausted: bool) -> prefs::AccountUsage {
        prefs::AccountUsage {
            info: KiroUsageInfo {
                current_usage: limit - remaining,
                usage_limit: limit,
                remaining,
                ..Default::default()
            },
            fetched_at_ms: 1,
            exhausted,
            exhausted_at_ms: exhausted.then_some(1),
        }
    }

    #[test]
    fn new_session_picks_highest_remaining_credits() {
        let candidates = vec![
            candidate("a", true, false),
            candidate("b", true, false),
            candidate("unusable", false, false),
        ];
        let usages = HashMap::from([
            ("a".to_string(), usage(10.0, 100.0, false)),
            ("b".to_string(), usage(80.0, 100.0, false)),
            ("unusable".to_string(), usage(999.0, 1000.0, false)),
        ]);
        let ranked = rank_candidates(&candidates, &usages, 1000, &HashSet::new());
        assert_eq!(ranked, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn unknown_credits_rank_after_known_and_preferred_breaks_ties() {
        let candidates = vec![
            candidate("unknown", true, false),
            candidate("low", true, false),
            candidate("high-first", true, false),
            candidate("high-preferred", true, true),
        ];
        let usages = HashMap::from([
            ("low".to_string(), usage(1.0, 100.0, false)),
            ("high-first".to_string(), usage(50.0, 100.0, false)),
            ("high-preferred".to_string(), usage(50.0, 100.0, false)),
        ]);
        let ranked = rank_candidates(&candidates, &usages, 1000, &HashSet::new());
        assert_eq!(
            ranked,
            vec![
                "high-preferred".to_string(),
                "high-first".to_string(),
                "low".to_string(),
                "unknown".to_string(),
            ]
        );
    }

    #[test]
    fn exhausted_or_zero_credit_accounts_are_not_eligible() {
        let candidates = vec![
            candidate("exhausted", true, false),
            candidate("zero", true, false),
            candidate("fresh", true, false),
        ];
        let usages = HashMap::from([
            ("exhausted".to_string(), usage(50.0, 100.0, true)),
            ("zero".to_string(), usage(0.0, 100.0, false)),
            ("fresh".to_string(), usage(5.0, 100.0, false)),
        ]);
        assert_eq!(
            rank_candidates(&candidates, &usages, 1000, &HashSet::new()),
            vec!["fresh".to_string()]
        );
    }

    #[test]
    fn exhausted_account_recovers_after_reset_time() {
        let candidates = vec![candidate("a", true, false), candidate("b", true, false)];
        let mut a = usage(0.0, 100.0, true);
        a.info.next_reset_at = Some("2026-01-01T00:00:00Z".to_string());
        let usages = HashMap::from([
            ("a".to_string(), a),
            ("b".to_string(), usage(5.0, 100.0, false)),
        ]);
        // 重置时刻之前：a 不可选
        let before = crate::kiro::auth::parse_expiry_ms("2025-12-31T23:59:59Z").unwrap();
        assert_eq!(
            rank_candidates(&candidates, &usages, before, &HashSet::new()),
            vec!["b".to_string()]
        );
        // 过了重置时刻：a 重新可用（额度未知，排在有快照的 b 之后，但仍可被选到）
        let after = crate::kiro::auth::parse_expiry_ms("2026-01-01T00:00:01Z").unwrap();
        let ranked = rank_candidates(&candidates, &usages, after, &HashSet::new());
        assert_eq!(ranked, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn single_mode_uses_only_preferred_account() {
        let candidates = vec![
            candidate("preferred", true, true),
            candidate("rich", true, false),
        ];
        let usages = HashMap::from([
            ("preferred".to_string(), usage(5.0, 100.0, false)),
            ("rich".to_string(), usage(99.0, 100.0, false)),
        ]);
        // 哪怕 rich 积分更多，单账号模式也只用 preferred
        assert_eq!(
            pick_account(UsageMode::Single, &candidates, &usages, 1000, &HashSet::new()),
            Some("preferred".to_string())
        );

        // preferred 耗尽：直接 None（不切到 rich）
        let usages = HashMap::from([
            ("preferred".to_string(), usage(0.0, 100.0, true)),
            ("rich".to_string(), usage(99.0, 100.0, false)),
        ]);
        assert_eq!(
            pick_account(UsageMode::Single, &candidates, &usages, 1000, &HashSet::new()),
            None
        );

        // preferred 不可用：同样不切到 rich
        let candidates = vec![
            candidate("preferred", false, true),
            candidate("rich", true, false),
        ];
        let usages = HashMap::from([("rich".to_string(), usage(99.0, 100.0, false))]);
        assert_eq!(
            pick_account(UsageMode::Single, &candidates, &usages, 1000, &HashSet::new()),
            None
        );
    }

    #[test]
    fn sequential_mode_follows_list_order_and_skips_unavailable() {
        let candidates = vec![
            candidate("first", true, false),
            candidate("second", true, false),
            candidate("third", true, false),
        ];
        let usages = HashMap::from([
            ("first".to_string(), usage(1.0, 100.0, false)),
            ("second".to_string(), usage(0.0, 100.0, false)),
            ("third".to_string(), usage(99.0, 100.0, false)),
        ]);
        // 顺序模式不看积分：first 可用就用 first
        assert_eq!(
            pick_account(UsageMode::Sequential, &candidates, &usages, 1000, &HashSet::new()),
            Some("first".to_string())
        );

        // first 刚耗尽被排除 → 跳过耗尽的 second → third
        let excluded = HashSet::from(["first".to_string()]);
        assert_eq!(
            pick_account(UsageMode::Sequential, &candidates, &usages, 1000, &excluded),
            Some("third".to_string())
        );

        // 全部耗尽 / 排除 → None
        let excluded = HashSet::from(["first".to_string(), "third".to_string()]);
        assert_eq!(
            pick_account(UsageMode::Sequential, &candidates, &usages, 1000, &excluded),
            None
        );
    }

    #[test]
    fn credit_mode_still_picks_highest_remaining() {
        let candidates = vec![
            candidate("first", true, false),
            candidate("second", true, false),
        ];
        let usages = HashMap::from([
            ("first".to_string(), usage(1.0, 100.0, false)),
            ("second".to_string(), usage(99.0, 100.0, false)),
        ]);
        assert_eq!(
            pick_account(UsageMode::Credit, &candidates, &usages, 1000, &HashSet::new()),
            Some("second".to_string())
        );
    }

    #[test]
    fn quota_classifier_matches_quota_errors_but_not_model_errors() {
        assert!(is_quota_exhausted(402, "payment required"));
        assert!(is_quota_exhausted(429, "slow down"));
        assert!(is_quota_exhausted(
            400,
            r#"{"message":"ServiceQuotaExceededException: You have reached the limit","reason":"MONTHLY_REQUEST_COUNT"}"#
        ));
        assert!(is_quota_exhausted(400, "usage limit reached"));
        assert!(!is_quota_exhausted(
            400,
            r#"{"message":"INVALID_MODEL_ID","reason":"INVALID_MODEL_ID"}"#
        ));
        assert!(!is_quota_exhausted(500, "internal error"));
    }

    #[test]
    fn session_key_prefers_explicit_fields_and_falls_back_to_first_user_message() {
        use tiny_http::{Header, Method, TestRequest};
        let body = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{ "role": "user", "content": "帮我重构登录模块" }],
        });
        let request = TestRequest::new()
            .with_method(Method::Post)
            .with_path("/v1/messages")
            .with_header(Header::from_bytes("x-session-id", "sess-123").unwrap())
            .into();
        assert_eq!(session_key(&request, &body), "s:sess-123");

        let claude_code_body = serde_json::json!({
            "model": "claude-opus-5",
            "metadata": { "user_id": "user_abc_account_def_session_9f8e7d6c-1111" },
            "messages": [{ "role": "user", "content": "hi" }],
        });
        let request = TestRequest::new()
            .with_method(Method::Post)
            .with_path("/v1/messages")
            .into();
        assert_eq!(session_key(&request, &claude_code_body), "s:9f8e7d6c-1111");

        let codex_body = serde_json::json!({
            "model": "claude-opus-5",
            "prompt_cache_key": "codex-conv-1",
            "input": [{ "role": "user", "content": "hello" }],
        });
        let request = TestRequest::new()
            .with_method(Method::Post)
            .with_path("/openai/v1/responses")
            .into();
        assert_eq!(session_key(&request, &codex_body), "s:codex-conv-1");

        // 无显式会话字段：同一首条消息 → 同一会话；换一条 → 新会话
        let request = TestRequest::new()
            .with_method(Method::Post)
            .with_path("/v1/messages")
            .into();
        let first = session_key(&request, &body);
        let same = session_key(&request, &body);
        assert_eq!(first, same);
        let other = serde_json::json!({
            "model": "claude-opus-5",
            "messages": [{ "role": "user", "content": "另起一个会话" }],
        });
        assert_ne!(first, session_key(&request, &other));
    }
}
