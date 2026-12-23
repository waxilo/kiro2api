//! 最近请求日志：记录「什么时间、用哪个账号、用了什么模型」。
//!
//! 只存进程内环形缓冲（最新在前，最多 200 条），不落盘 —— 重启应用即清空。
//! 记录点在 `kiro::server` 的 `RequestPlan::prepare` 成功返回前：一次为某账号准备好
//! 出站请求记一条（积分用尽换号会再记一条，如实反映实际用到的账号）。
//! 账号展示名优先取已识别邮箱（`prefs.accountIdentities`），其次云池条目的
//! `account.json`（email / label），都没有则退回账号 id 的短名。

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tauri::Emitter;

const MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestLogEntry {
    /// 记录时刻（Unix 毫秒）。
    pub ts: i64,
    pub account_id: String,
    pub account_label: String,
    /// 实际解析到的公开模型 id（如 `claude-sonnet-4-5`）。
    pub model: String,
}

static LOG: OnceLock<Mutex<VecDeque<RequestLogEntry>>> = OnceLock::new();

fn queue() -> &'static Mutex<VecDeque<RequestLogEntry>> {
    LOG.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_ENTRIES)))
}

/// 账号展示名：邮箱 → 云池条目的 email / label → 短 id。
fn account_label(account_id: &str, dir: &Path) -> String {
    if let Some(email) = crate::prefs::account_identities()
        .get(account_id)
        .and_then(|identity| identity.email.clone())
        .filter(|value| !value.trim().is_empty())
    {
        return email;
    }
    if let Ok(raw) = std::fs::read_to_string(dir.join("account.json")) {
        if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) {
            for key in ["email", "label"] {
                if let Some(value) = meta
                    .get(key)
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    return value.to_string();
                }
            }
        }
    }
    let tail = account_id.rsplit(':').next().unwrap_or(account_id);
    if tail == "default" || tail == "legacy" {
        return "默认凭据".to_string();
    }
    if tail.len() > 4 {
        tail[tail.len() - 4..].to_string()
    } else {
        tail.to_string()
    }
}

/// 记一条请求并推送给前端（`log://request` 负载为单条记录）。
pub(crate) fn record(account_id: &str, dir: &Path, model: &str) {
    let entry = RequestLogEntry {
        ts: chrono::Utc::now().timestamp_millis(),
        account_id: account_id.to_string(),
        account_label: account_label(account_id, dir),
        model: model.to_string(),
    };
    if let Ok(mut guard) = queue().lock() {
        guard.push_front(entry.clone());
        guard.truncate(MAX_ENTRIES);
    }
    if let Some(app) = crate::APP_HANDLE.get() {
        let _ = app.emit("log://request", &entry);
    }
}

/// 当前全部条目（最新在前）。
pub(crate) fn snapshot() -> Vec<RequestLogEntry> {
    queue()
        .lock()
        .map(|guard| guard.iter().cloned().collect())
        .unwrap_or_default()
}

#[tauri::command]
pub fn k2a_request_log() -> Vec<RequestLogEntry> {
    snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keeps_latest_first_and_caps_entries() {
        if let Ok(mut guard) = queue().lock() {
            guard.clear();
        }
        // 无账号身份缓存时回退到短 id；default 归为「默认凭据」。
        record("login:abcdef123456", Path::new(""), "claude-sonnet-4-5");
        record("default", Path::new(""), "claude-opus-5");
        let entries = snapshot();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].account_id, "default");
        assert_eq!(entries[0].account_label, "默认凭据");
        assert_eq!(entries[0].model, "claude-opus-5");
        assert_eq!(entries[1].account_label, "3456");

        for index in 0..MAX_ENTRIES + 5 {
            record(&format!("login:acc-{index:04}"), Path::new(""), "m");
        }
        let entries = snapshot();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert!(entries[0].account_id.ends_with(&format!("{:04}", MAX_ENTRIES + 4)));
        // 最早被挤掉
        assert!(!entries.iter().any(|entry| entry.account_id == "login:abcdef123456"));
        if let Ok(mut guard) = queue().lock() {
            guard.clear();
        }
    }
}
