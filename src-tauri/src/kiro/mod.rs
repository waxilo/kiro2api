//! Kiro 反代内核：把 Kiro（AWS Kiro IDE）私有 API 翻译成两套公开协议。
//!
//! - `auth`：Kiro IDE SSO 凭据读取 + OIDC token 刷新 + 账户模型/额度查询
//! - `login`：设备码登录（Builder ID / IdC），凭据写进 kiro2api 自有目录
//! - `eventstream`：AWS Event Stream 二进制帧解析
//! - `media`：公网图片 URL 归一化（下载转 base64，SSRF 收口）
//! - `models`：模型名映射 / effort 归一化 / token 估算 / 模型能力 schema
//! - `transform`：Anthropic ↔ Kiro 请求响应转换
//! - `openai`：OpenAI Chat Completions 兼容层（入参归一化 + 出参翻译）
//! - `responses`：OpenAI Responses API 兼容层（Codex CLI 专用入口，复用 openai 的归一化链）
//! - `server`：本地 HTTP 代理，同一端口按路径分流各套协议
//! - `service`：应用层集成（Tauri 命令、配置持久化、凭据定时刷新）
//!
//! 协议内核移植自 https://github.com/aristra/kiro2cli（MIT License），
//! 与 Kiro 上游事实源（`runtime.us-east-1.kiro.dev`）的对接细节保持一致。

pub mod auth;
pub mod cli_bridge;
pub mod eventstream;
pub mod login;
pub mod media;
pub mod models;
pub mod net;
pub mod openai;
pub mod responses;
pub mod server;
pub mod service;
pub mod sidecar;
pub mod transform;
pub mod upstream_responses;

pub use login::*;
pub use service::*;
