//! 出站通道：Claude 系模型改走上游新接口 `POST {runtime}v1/responses`。
//!
//! 背景（2026-12-03 排查）：Kiro 控制面 `ListAvailableModels` 把 Claude 全系撤下，
//! 老接口 `GenerateAssistantResponse` 对所有 Claude/GPT 直接回 `INVALID_MODEL_ID`；
//! 桌面 IDE 已切到 `POST runtime.us-east-1.kiro.dev/v1/responses`（OpenAI Responses
//! 形状，上游再翻译成 Bedrock Converse），Claude 的访问被门控在这条新通道后面。
//! 本模块把归一化后的 Anthropic 请求体翻译成该形状，并把上游的 Responses SSE
//! 事件流适配回内部 `KiroEvent` 词汇（`assistantResponseEvent` /
//! `reasoningContentEvent` / `toolUseEvent` / `metadataEvent`），下游两条出参
//! 管道（Anthropic SSE / OpenAI SSE / Responses SSE）与收集器零改动。
//!
//! 协议实测结论（glm-5 直打上游取证，2026-12-03）：
//! - `tools` 用 Responses 平铺函数形状（`{type:"function", name, parameters}`），
//!   **不送 `tool_choice`**（上游对部分模型回 `unsupported_parameter`）；
//! - 历史里的工具往返用 `function_call` / `function_call_output` item，
//!   声明了工具时上游自动落 Bedrock 的 toolConfig；
//! - 系统提示词**不**走 `instructions`（该账户未开通 systemPrompt 字段，实测 400），
//!   与 IDE 同款并入首条 user 输入；
//! - `reasoning.effort` 映射 additionalModelRequestFields（不支持该字段的模型显式报错）；
//! - 图片走 `input_image` 的 data: URL；文档走 `input_file`。
//!
//! 出站 SSE 的语义映射：
//! - `response.output_text.delta` → `assistantResponseEvent{content}`
//! - `response.reasoning_text.delta` / `reasoning_summary_text.delta` → `reasoningContentEvent{text}`
//! - `output_item.added(function_call)` + `function_call_arguments.delta` →
//!   `toolUseEvent` 的开块与字符串增量；`output_item.done` 负责收口（stop）
//! - `response.completed` / `response.incomplete` → `metadataEvent{stopReason}`
//! - `response.failed` / 顶层 `error` → 适配器的读错误（走既有失败收尾，不静默）

use std::collections::HashMap;
use std::io::{self, Read};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::kiro::eventstream::{encode_frame, KiroEvent};

/// 老接口的 x-amz-target；仅用于文档对照，本模块不发它。
const RUNTIME_RESPONSES_PATH: &str = "v1/responses";

/// 该模型是否走新出站通道。
///
/// 目前只路由 Claude 系：它们已被老接口点名拒绝（`INVALID_MODEL_ID`），
/// 新通道是唯一希望。GPT 系同样被老接口拒绝，但尚未在新通道验证，
/// 验证通过后把前缀加进来即可。
pub fn uses_responses_channel(kiro_model: &str) -> bool {
    kiro_model.starts_with("claude")
}

/// 新通道的完整端点 URL。`runtime_url` 以 `/` 结尾（与老路径共用同一配置）。
pub fn responses_endpoint(runtime_url: &str) -> String {
    format!("{}/{}", runtime_url.trim_end_matches('/'), RUNTIME_RESPONSES_PATH)
}

// ============ 请求构造：Anthropic → Responses ============

/// 把归一化后的 Anthropic 请求体翻译成 `POST /v1/responses` 的请求体。
///
/// 入参 `body` 是三条入口（Anthropic / OpenAI Chat / OpenAI Responses）归一化后的
/// Anthropic 形状，与 `transform::build_kiro_request` 的输入同一口径。
/// `stream` 恒为 `true`：非流式路径由调用方整体收包再解析，协议上少一个分支。
pub fn build_responses_request(
    body: &Value,
    kiro_model: &str,
    profile_arn: Option<&str>,
) -> Result<Value, String> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !messages
        .iter()
        .any(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        return Err("messages must contain at least one user message.".to_string());
    }

    let mut input: Vec<Value> = Vec::new();
    for message in &messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        input.extend(anthropic_message_to_response_items(
            role,
            message.get("content").unwrap_or(&Value::Null),
        ));
    }
    if input.is_empty() {
        // 与老路径的空消息兜底同义：上游不接受空输入
        input.push(json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": "." }],
        }));
    }

    // systemPrompt（instructions）字段对该账户未开放：实测回 400
    // "systemPrompt field is not enabled for this user"（2026-12-04）。与 IDE 同款：
    // 系统提示词并入首条 user 输入，绝不发送 instructions。
    let system = super::transform::system_to_text(body.get("system").unwrap_or(&Value::Null));
    if !system.trim().is_empty() {
        input.insert(0, json!({ "role": "user", "content": system }));
    }

    // 上游要把 input items 翻译成 Bedrock Converse，toolResult 必须配得上前面的
    // toolUse。Codex 长会话被压缩 / 中断后，历史里可能出现孤儿 function_call_output
    // 或重复 call_id —— 任何一种都会被上游判成 request_body_invalid（2026-12-08 事故）。
    // 发送前把结构修正到不变量成立，见 `sanitize_tool_roundtrips`。
    sanitize_tool_roundtrips(&mut input);

    let mut request = Map::new();
    request.insert("model".to_string(), json!(kiro_model));
    request.insert("input".to_string(), Value::Array(input));
    request.insert("stream".to_string(), json!(true));
    request.insert("origin".to_string(), json!("AI_EDITOR"));
    if let Some(arn) = profile_arn.filter(|arn| !arn.trim().is_empty()) {
        request.insert("profileArn".to_string(), json!(arn));
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let converted = tools
            .iter()
            .filter_map(anthropic_tool_to_responses)
            .collect::<Vec<_>>();
        if !converted.is_empty() {
            request.insert("tools".to_string(), Value::Array(converted));
        }
    }

    // 注意：不送 max_output_tokens —— 实测上游回 unsupported_parameter（2026-12-03）；
    // 也不送 tool_choice（同样实测被拒）。两者缺省时上游行为正常。

    if let Some(effort) = requested_reasoning_effort(body) {
        request.insert("reasoning".to_string(), json!({ "effort": effort }));
    }

    // 与 IDE 同形状的元数据；conversation_id 若客户端给了就沿用，便于日志对账。
    let conversation_id = body
        .get("metadata")
        .and_then(|m| m.get("conversation_id"))
        .and_then(Value::as_str)
        .map(|id| id.to_string())
        .unwrap_or_else(|| format!("sess_proxy_{}", Uuid::new_v4().simple()));
    request.insert(
        "metadata".to_string(),
        json!({
            "kiro:agent_mode": "agent",
            "kiro:conversation_id": conversation_id,
            "kiro:agent_continuation_id": Uuid::new_v4().to_string(),
        }),
    );

    Ok(Value::Object(request))
}

/// 工具往返配对审计：把 input items 修正到「每个 function_call_output 都能配上前面的
/// function_call，且 call_id 唯一」的不变量上。
///
/// - 孤儿 output（找不到前置调用：会话压缩 / 中断把调用侧丢了）→ 就地折成一条
///   user 文本 item，内容按工具结果上限截断保留，注明原 call_id；
/// - 重复 call_id（同一 id 被多次声明）→ 后出现的调用改写为 `<id>#<序号>`，
///   其配对 output 同步改写；配对规则是「output 归属最近一个未被消费的同 id 调用」，
///   与 Codex call→output 按序成对的历史形状一致；
/// - call_id 缺失的调用补 `call_gen_<n>`，避免空 id 上游必拒。
fn sanitize_tool_roundtrips(items: &mut Vec<Value>) {
    use std::collections::VecDeque;

    // raw call_id → 尚未被 output 消费的 concrete id 队列（按出现顺序）
    let mut pending: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut synthetic_seq = 0usize;
    let mut orphans: Vec<(usize, String, String)> = Vec::new();

    for (idx, item) in items.iter_mut().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let raw = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let concrete = if raw.is_empty() {
                    synthetic_seq += 1;
                    format!("call_gen_{synthetic_seq}")
                } else {
                    let n = seen.entry(raw.clone()).or_insert(0);
                    *n += 1;
                    if *n == 1 {
                        raw.clone()
                    } else {
                        format!("{raw}#{n}")
                    }
                };
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("call_id".to_string(), json!(concrete.clone()));
                }
                pending.entry(raw).or_default().push_back(concrete);
            }
            Some("function_call_output") => {
                let raw = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let paired = pending.entry(raw.clone()).or_default().pop_front();
                match paired {
                    Some(concrete) => {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("call_id".to_string(), json!(concrete));
                        }
                    }
                    None => {
                        let text = item
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        orphans.push((idx, raw, text));
                    }
                }
            }
            _ => {}
        }
    }

    for (idx, raw, text) in orphans {
        let folded = super::transform::truncate_tool_result_text(&text);
        items[idx] = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!(
                    "[历史工具输出 {raw}]（找不到对应的调用记录，可能已被会话压缩丢弃）\n{folded}"
                ),
            }],
        });
    }
}

/// 请求体的结构画像：上游回 400（request_body_invalid 等）时打进诊断日志，
/// 让「结构性问题 vs 超大请求体」在下一次事故现场就能分辨。
pub fn body_profile(built: &Value) -> String {
    let bytes = serde_json::to_string(built).map(|s| s.len()).unwrap_or(0);
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut max_item = 0usize;
    let mut declared: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut orphans = 0usize;
    if let Some(items) = built.get("input").and_then(Value::as_array) {
        for item in items {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| item.get("role").and_then(Value::as_str))
                .unwrap_or("unknown")
                .to_string();
            *counts.entry(kind.clone()).or_insert(0) += 1;
            max_item = max_item.max(serde_json::to_string(item).map(|s| s.len()).unwrap_or(0));
            match kind.as_str() {
                "function_call" => {
                    let id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    declared.insert(id.to_string());
                }
                "function_call_output" => {
                    let id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    if !declared.contains(id) {
                        orphans += 1;
                    }
                }
                _ => {}
            }
        }
    }
    let tools = built
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| tools.len())
        .unwrap_or(0);
    let mut kinds: Vec<String> = counts.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    kinds.sort();
    format!(
        "bytes={bytes} input_items={} types=[{}] tools={tools} orphan_outputs={orphans} max_item_bytes={max_item}",
        counts.values().sum::<usize>(),
        kinds.join(",")
    )
}

/// effort 落位：显式写了 effort（哪怕写法不认识）就尊重显式值；显式关思考
/// （`thinking.disabled`）不送 reasoning；都没写补用户默认档。
///
/// 与老路径 `transform::resolve_effort` 的差异只在落点（Responses 的
/// `reasoning.effort` vs 老协议的 `additionalModelRequestFields`），决策口径一致。
fn requested_reasoning_effort(body: &Value) -> Option<String> {
    if super::transform::thinking_disabled(body) {
        return None;
    }
    let explicit = super::models::effort_is_specified(body)
        .then(|| super::models::get_requested_effort(body))
        .flatten();
    let level = explicit
        .map(|raw| {
            super::models::normalize_effort_level(Some(&raw))
                .unwrap_or_else(|| raw.trim().to_lowercase())
        })
        .or_else(|| Some(crate::settings::default_effort()));
    match level.as_deref() {
        // "none" 的语义是关思考：新协议没有对应的关闭写法，整块省略
        None | Some("none") | Some("") => None,
        Some(level) => Some(level.to_string()),
    }
}

/// Anthropic 单条消息 → Responses input items（0..n 条：tool_use/tool_result 各自成 item）。
fn anthropic_message_to_response_items(role: &str, content: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    let mut parts: Vec<Value> = Vec::new();
    let push_text = |parts: &mut Vec<Value>, text: &str| {
        if !text.is_empty() {
            let kind = if role == "assistant" { "output_text" } else { "input_text" };
            parts.push(json!({ "type": kind, "text": text }));
        }
    };

    match content {
        Value::String(text) => push_text(&mut parts, text),
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        push_text(&mut parts, block.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                    "image" => {
                        if let Some(url) = anthropic_image_data_url(block) {
                            parts.push(json!({ "type": "input_image", "image_url": url }));
                        }
                    }
                    "document" => {
                        if let Some(file) = anthropic_document_to_input_file(block) {
                            parts.push(file);
                        }
                    }
                    "tool_use" => {
                        // 工具调用不进 content parts，独立成 function_call item
                        if let Some(item) = anthropic_tool_use_to_function_call(block) {
                            flush_parts(&mut items, role, &mut parts);
                            items.push(item);
                        }
                    }
                    "tool_result" => {
                        if let Some(item) = anthropic_tool_result_to_function_call_output(block) {
                            flush_parts(&mut items, role, &mut parts);
                            items.push(item);
                        }
                    }
                    // thinking / redacted_thinking 等历史思维链不回传（老路径同样摊平丢弃）
                    _ => {}
                }
            }
        }
        _ => {}
    }
    flush_parts(&mut items, role, &mut parts);
    items
}

/// 把累积的 content parts 收口成一条 message item（有内容才收）。
fn flush_parts(items: &mut Vec<Value>, role: &str, parts: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let response_role = if role == "assistant" { "assistant" } else { "user" };
    items.push(json!({
        "type": "message",
        "role": response_role,
        "content": parts,
    }));
    parts.clear();
}

/// Anthropic image 块 → data: URL。http 来源已在 `normalize_media` 统一转 base64。
fn anthropic_image_data_url(block: &Value) -> Option<String> {
    let source = block.get("source")?;
    let media_type = source.get("media_type").and_then(Value::as_str)?;
    let data = source.get("data").and_then(Value::as_str)?;
    if data.is_empty() {
        return None;
    }
    Some(format!("data:{media_type};base64,{data}"))
}

/// Anthropic document 块 → Responses `input_file`。只有 file_id 的块照样下发，
/// 由上游显式报错（与老路径「读不到就说明」的口径一致，不静默丢弃）。
fn anthropic_document_to_input_file(block: &Value) -> Option<Value> {
    let mut file = json!({
        "filename": block.get("title").and_then(Value::as_str).unwrap_or("attachment"),
    });
    let source = block.get("source").unwrap_or(&Value::Null);
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media_type = source.get("media_type").and_then(Value::as_str).unwrap_or("application/pdf");
            let data = source.get("data").and_then(Value::as_str)?;
            if data.is_empty() {
                return None;
            }
            file["file_data"] = json!(format!("data:{media_type};base64,{data}"));
        }
        _ => return None,
    }
    Some(json!({ "type": "input_file", "file": file }))
}

/// Anthropic tool_use 块 → Responses `function_call` item。
fn anthropic_tool_use_to_function_call(block: &Value) -> Option<Value> {
    let name = block.get("name").and_then(Value::as_str)?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let call_id = block.get("id").and_then(Value::as_str).unwrap_or("");
    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
    Some(json!({
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string()),
    }))
}

/// Anthropic tool_result 块 → Responses `function_call_output` item。
fn anthropic_tool_result_to_function_call_output(block: &Value) -> Option<Value> {
    let call_id = block.get("tool_use_id").and_then(Value::as_str)?;
    Some(json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": tool_result_output_text(block.get("content").unwrap_or(&Value::Null)),
    }))
}

/// tool_result 的 content（字符串 / 块数组）→ 纯文本。
/// 与老路径同一把尺截断（`transform::truncate_tool_result_text`）：
/// 新通道此前不截断，Codex 长会话的超大工具输出会原样撑爆上游请求体。
fn tool_result_output_text(content: &Value) -> String {
    super::transform::truncate_tool_result_text(&match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    })
}

/// Anthropic tools → Responses 平铺函数工具。
fn anthropic_tool_to_responses(tool: &Value) -> Option<Value> {
    let name = tool.get("name").and_then(Value::as_str)?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let mut converted = json!({
        "type": "function",
        "name": name,
        "parameters": tool
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
    });
    if let Some(description) = tool.get("description").and_then(Value::as_str) {
        if !description.is_empty() {
            converted["description"] = json!(description);
        }
    }
    Some(converted)
}

// ============ 上游 HTTP ============

/// 与 Kiro IDE 完全一致的 User-Agent（MITM 网络层取证，2026-12-03）：
/// `KiroIDE <版本> <64位机器指纹> KAS/<版本> acp-client/kiro-ide`。
/// 旧实现的裸 `KiroIDE` 是错的（虽然门控不在此处，但保持与 IDE 同形状）。
pub(crate) const IDE_USER_AGENT: &str = "KiroIDE 1.6.32 787da7ef9c86cb58dc7f6bcd06d86ce8e969b7e15d6a1959cd21c5da0204da45 KAS/0.66.146 acp-client/kiro-ide";

/// 新通道的请求头。与 IDE 完全一致（MITM 网络层完整取证，2026-12-03/04）：
/// - `x-amzn-kiro-origin` / `x-amzn-kiro-profile` / `x-amzn-kiro-attempt` / `x-amzn-kiro-fallback`
///   是老协议没有的四件套；
/// - attempt 格式是 `1;max=3`（**没有 attempt= 前缀**，旧实现的 `attempt=1;max=6` 是错的）；
/// - optout=true、fallback `0;max=0`（必带）；
/// - `TokenType: SSO_OIDC` 与老协议一致。
fn build_responses_headers(auth: &super::auth::Auth, profile_arn: &str) -> Result<reqwest::header::HeaderMap, String> {
    let authorization = auth
        .get_authorization()?
        .ok_or_else(|| "Missing Kiro credentials. Sign in to Kiro IDE first.".to_string())?;
    let mut headers = reqwest::header::HeaderMap::new();
    let mut pairs = vec![
        ("authorization", authorization.as_str()),
        ("tokentype", "SSO_OIDC"),
        ("content-type", "application/json"),
        ("x-amzn-kiro-origin", "AI_EDITOR"),
        ("x-amzn-codewhisperer-optout", "true"),
        ("x-amzn-kiro-attempt", "1;max=3"),
        ("x-amzn-kiro-fallback", "0;max=0"),
        ("user-agent", IDE_USER_AGENT),
    ];
    if !profile_arn.trim().is_empty() {
        pairs.push(("x-amzn-kiro-profile", profile_arn));
    }
    for (name, value) in pairs {
        headers.insert(name, value.parse().map_err(|e| format!("Invalid header {name}: {e}"))?);
    }
    Ok(headers)
}

/// 新通道的 POST：claude 出站**必经 Electron sidecar**（门控在 TLS/h2 传输指纹，
/// rustls/OpenSSL 直发无论头/body 多一致都是 404，2026-12-04 MITM 定案）；
/// 依赖未安装/损坏时给出指向设置页的人话错误。401/403 时与老协议一样先刷一次
/// token 再重试。
///
/// `client` 不再直接使用（出站传输层换成 sidecar），保留参数以维持既有调用点形状。
pub fn responses_post(
    _client: &reqwest::blocking::Client,
    auth: &super::auth::Auth,
    url: &str,
    body: &Value,
) -> Result<reqwest::blocking::Response, String> {
    let profile_arn = body
        .get("profileArn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let do_post = || -> Result<reqwest::blocking::Response, String> {
        let headers = build_responses_headers(auth, &profile_arn)?;
        // HeaderMap → 保序键值对（fetch 载荷形状），Authorization 等都是合法可见字符
        let pairs: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    value.to_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        let payload = super::sidecar::build_fetch_payload(
            url,
            &pairs,
            &serde_json::to_string(body).map_err(|e| format!("序列化请求体失败: {e}"))?,
        );
        let port = super::sidecar::ensure_running()?;
        super::sidecar::proxy_fetch(port, &payload)
    };
    let mut response = do_post()?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        auth.report_upstream_auth_failure(status);
        if auth.refresh_after_auth_failure()? {
            response = do_post()?;
            auth.report_upstream_auth_failure(response.status());
        }
    }
    Ok(response)
}

/// 从新通道的错误体里提取人话：优先 `error.message`（Responses 风格），
/// 再退回老协议的 `message` / `reason`。
fn responses_error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| v.get("message"))
                .or_else(|| v.get("reason"))
                .and_then(Value::as_str)
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| text.to_string())
}

// ============ SSE → KiroEvent 适配 ============

/// 翻译一条 Responses SSE 事件 → 0..n 条内部事件。
///
/// `tools` 记录「item_id → (call_id, name)」用于把不带 call_id 的增量事件
/// 归位；`saw_delta` 记录已按字符串增量外发的调用 —— 收口时这些调用不能再带
/// input（`toolUseEvent` 的字符串 input 是**追加**语义，重发全量会拼接出脏 JSON）。
fn translate_response_event(
    event: &Value,
    tools: &mut HashMap<String, (String, String)>,
    saw_delta: &mut std::collections::HashSet<String>,
) -> Vec<KiroEvent> {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    match event_type {
        "response.output_text.delta" => {
            let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
            if delta.is_empty() {
                return Vec::new();
            }
            vec![KiroEvent {
                event_type: "assistantResponseEvent".to_string(),
                payload: json!({ "content": delta }),
            }]
        }
        "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
            let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
            if delta.is_empty() {
                return Vec::new();
            }
            vec![KiroEvent {
                event_type: "reasoningContentEvent".to_string(),
                payload: json!({ "text": delta }),
            }]
        }
        "response.output_item.added" => {
            let item = event.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Vec::new();
            }
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            if item_id.is_empty() || call_id.is_empty() {
                return Vec::new();
            }
            tools.insert(item_id, (call_id.clone(), name.clone()));
            vec![KiroEvent {
                event_type: "toolUseEvent".to_string(),
                payload: json!({ "toolUseId": call_id, "name": name, "stop": false }),
            }]
        }
        "response.function_call_arguments.delta" => {
            let Some(delta) = event.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty()) else {
                return Vec::new();
            };
            let Some((call_id, _)) = event.get("item_id").and_then(Value::as_str).and_then(|id| tools.get(id)) else {
                return Vec::new();
            };
            saw_delta.insert(event.get("item_id").and_then(Value::as_str).unwrap_or("").to_string());
            vec![KiroEvent {
                event_type: "toolUseEvent".to_string(),
                payload: json!({ "toolUseId": call_id, "input": delta, "stop": false }),
            }]
        }
        "response.output_item.done" => {
            let item = event.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Vec::new();
            }
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let (call_id, _) = match tools.get(item_id) {
                Some(entry) => entry.clone(),
                None => return Vec::new(),
            };
            tools.remove(item_id);
            // 已按增量外发过：只发 stop（字符串 input 是追加语义，不能重发全量）；
            // 没发过：用对象 input 一次落定（对象语义是替换，覆盖空累积）。
            let payload = if saw_delta.remove(item_id) {
                json!({ "toolUseId": call_id, "stop": true })
            } else {
                let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                let input = if arguments.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))
                };
                json!({ "toolUseId": call_id, "input": input, "stop": true })
            };
            vec![KiroEvent {
                event_type: "toolUseEvent".to_string(),
                payload,
            }]
        }
        "response.completed" => {
            let has_tool_call = event
                .pointer("/response/output")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
                })
                .unwrap_or(false);
            vec![KiroEvent {
                event_type: "metadataEvent".to_string(),
                payload: json!({ "stopReason": if has_tool_call { "TOOL_USE" } else { "END_TURN" } }),
            }]
        }
        "response.incomplete" => {
            let reason = event
                .pointer("/response/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stop = if reason == "max_output_tokens" { "MAX_TOKENS" } else { "END_TURN" };
            vec![KiroEvent {
                event_type: "metadataEvent".to_string(),
                payload: json!({ "stopReason": stop }),
            }]
        }
        "response.failed" => {
            // 错误由适配器转成读失败：走既有失败收尾（API Error 文本 + record_failure）
            vec![KiroEvent {
                event_type: "responsesUpstreamError".to_string(),
                payload: json!({
                    "message": event
                        .pointer("/response/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("upstream response failed"),
                }),
            }]
        }
        "error" => {
            vec![KiroEvent {
                event_type: "responsesUpstreamError".to_string(),
                payload: json!({
                    "message": event
                        .get("message")
                        .or_else(|| event.get("error").and_then(|e| e.get("message")))
                        .and_then(Value::as_str)
                        .unwrap_or("upstream stream error"),
                }),
            }]
        }
        _ => Vec::new(),
    }
}

/// 从一段 SSE 文本里抽出完整的 `data:` JSON 事件（按空行分帧）。
/// `[DONE]` 哨兵返回 None 占位——调用方跳过即可。
fn sse_data_events(block: &str) -> Vec<Option<Value>> {
    let mut data_lines: Vec<&str> = Vec::new();
    for line in block.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
        // `event:` 行只是注释性的；事件类型以 data 内的 `type` 字段为准
    }
    if data_lines.is_empty() {
        return Vec::new();
    }
    let joined = data_lines.join("\n");
    if joined.trim() == "[DONE]" {
        return vec![None];
    }
    match serde_json::from_str::<Value>(&joined) {
        Ok(event) => vec![Some(event)],
        Err(_) => Vec::new(),
    }
}

/// 把整段 Responses SSE 文本解析成事件序列（非流式路径用）。
pub fn parse_responses_sse(text: &str) -> Vec<Value> {
    let mut events = Vec::new();
    for block in text.split("\n\n") {
        for event in sse_data_events(block) {
            if let Some(event) = event {
                events.push(event);
            }
        }
    }
    events
}

/// 流式适配器：上游 Responses SSE 字节流 → 内部 Event Stream 二进制帧字节流。
///
/// 实现了 `Read`，直接插在既有出参管道（`pipe_kiro_body_to_*_sse`）前面，
/// 管道零改动。上游失败事件（`response.failed` / `error`）转成读错误 ——
/// 管道的错误路径会发「API Error」文本并返回不干净结束，健康计数随之记录失败，
/// 不静默。
pub struct ResponsesEventAdapter<R: Read> {
    inner: R,
    /// 尚未消费的上游字节
    buf: String,
    /// 已翻译、等待下游读取的帧字节
    out: Vec<u8>,
    out_pos: usize,
    upstream_done: bool,
    error: Option<String>,
    tools: HashMap<String, (String, String)>,
    saw_delta: std::collections::HashSet<String>,
}

impl<R: Read> ResponsesEventAdapter<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: String::new(),
            out: Vec::new(),
            out_pos: 0,
            upstream_done: false,
            error: None,
            tools: HashMap::new(),
            saw_delta: std::collections::HashSet::new(),
        }
    }

    /// 处理一块上游字节：分帧、翻译、编码成内部帧追加到 out。
    fn consume_chunk(&mut self, bytes: &[u8]) {
        let decoded = String::from_utf8_lossy(bytes);
        self.buf.push_str(&decoded);
        // 按空行分帧；SSE 规范允许 \r\n，统一成 \n 再找边界
        loop {
            let normalized = self.buf.replace("\r\n", "\n");
            let Some(mut end) = normalized.find("\n\n") else {
                self.buf = normalized;
                return;
            };
            end += 2;
            let block = normalized[..end].to_string();
            self.buf = normalized[end..].to_string();
            for event in sse_data_events(&block) {
                let Some(event) = event else { continue };
                for translated in translate_response_event(&event, &mut self.tools, &mut self.saw_delta) {
                    if translated.event_type == "responsesUpstreamError" {
                        let message = translated
                            .payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("upstream stream error")
                            .to_string();
                        if self.error.is_none() {
                            self.error = Some(message);
                        }
                        continue;
                    }
                    self.out
                        .extend_from_slice(&encode_frame(&translated.event_type, &translated.payload));
                }
            }
        }
    }
}

impl<R: Read> Read for ResponsesEventAdapter<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // 先吐已翻译的数据
            if self.out_pos < self.out.len() {
                let n = std::cmp::min(buf.len(), self.out.len() - self.out_pos);
                buf[..n].copy_from_slice(&self.out[self.out_pos..self.out_pos + n]);
                self.out_pos += n;
                if self.out_pos == self.out.len() {
                    self.out.clear();
                    self.out_pos = 0;
                }
                return Ok(n);
            }
            if self.upstream_done {
                if let Some(message) = &self.error {
                    let message = message.clone();
                    self.error = None;
                    return Err(io::Error::new(io::ErrorKind::Other, message));
                }
                return Ok(0);
            }
            let mut chunk = [0u8; 8192];
            match self.inner.read(&mut chunk) {
                Ok(0) => {
                    self.upstream_done = true;
                    // 尾部可能还有一块没等到空行的数据
                    let tail = std::mem::take(&mut self.buf);
                    if !tail.trim().is_empty() {
                        let tail = format!("{tail}\n\n");
                        self.consume_chunk(tail.as_bytes());
                    }
                }
                Ok(n) => self.consume_chunk(&chunk[..n]),
                Err(e) => {
                    self.upstream_done = true;
                    if self.error.is_none() {
                        self.error = Some(format!("读取上游流失败: {e}"));
                    }
                }
            }
        }
    }
}

// ============ 非流式收集 ============

/// 非流式路径：整体收包 → SSE 解析 → 内部事件。调用方继续用
/// `collect_kiro_text` / 既有校验链，零改动。
pub fn collect_responses_events(
    response: reqwest::blocking::Response,
) -> Result<Vec<KiroEvent>, String> {
    let status = response.status();
    let bytes = response.bytes().map_err(|e| e.to_string())?.to_vec();
    let text = String::from_utf8_lossy(&bytes).to_string();
    if !status.is_success() {
        return Err(responses_error_message(&text));
    }
    let mut events = Vec::new();
    // 工具调用状态跨事件共享：added 登记的 call_id/name 要供后续 delta/done 归位
    let mut tools = HashMap::new();
    let mut saw_delta = std::collections::HashSet::new();
    for upstream in parse_responses_sse(&text) {
        for translated in translate_response_event(&upstream, &mut tools, &mut saw_delta) {
            if translated.event_type == "responsesUpstreamError" {
                let message = translated
                    .payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error");
                return Err(message.to_string());
            }
            events.push(translated);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const ARN: &str = "arn:aws:codewhisperer:us-east-1:264301052632:profile/HXR7UMNWQ4YU";

    #[test]
    fn channel_routes_claude_only() {
        assert!(uses_responses_channel("claude-opus-5.5"));
        assert!(uses_responses_channel("claude-sonnet-4.5"));
        assert!(!uses_responses_channel("glm-5"));
        assert!(!uses_responses_channel("gpt-5.6-terra"));
        assert!(!uses_responses_channel("qwen3-coder-next"));
    }

    #[test]
    fn endpoint_appends_path_without_double_slash() {
        assert_eq!(
            responses_endpoint("https://runtime.us-east-1.kiro.dev/"),
            "https://runtime.us-east-1.kiro.dev/v1/responses"
        );
        assert_eq!(
            responses_endpoint("https://runtime.us-east-1.kiro.dev"),
            "https://runtime.us-east-1.kiro.dev/v1/responses"
        );
    }

    #[test]
    fn builds_request_from_anthropic_body() {
        let body = json!({
            "system": "be terse",
            "messages": [
                { "role": "user", "content": "list files" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_1", "name": "Bash", "input": { "command": "ls" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_1", "content": "-rw a.txt" },
                    { "type": "text", "text": "now summarize" }
                ]},
            ],
            "tools": [{ "name": "Bash", "description": "run a command",
                        "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } } }],
            "max_tokens": 2048,
            "output_config": { "effort": "high" },
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        assert_eq!(built["model"], "claude-opus-5.5");
        assert_eq!(built["profileArn"], ARN);
        assert_eq!(built["stream"], true);
        assert_eq!(built["origin"], "AI_EDITOR");
        // systemPrompt 字段未对该账户开放：绝不发送 instructions，系统提示词并入首条输入
        assert!(built.get("instructions").is_none(), "instructions 实测被上游拒绝（systemPrompt 未开通），绝不发送");
        assert_eq!(built["reasoning"]["effort"], "high");
        assert!(built.get("tool_choice").is_none(), "tool_choice 实测被上游拒收，绝不发送");
        assert!(built.get("max_output_tokens").is_none(), "max_output_tokens 实测被上游拒收，绝不发送");

        let input = built["input"].as_array().unwrap();
        assert_eq!(input.len(), 5);
        // input[0] 是并入的系统提示词（IDE 同款：role user + 纯字符串 content）
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"], "be terse");
        assert!(input[0].get("type").is_none(), "系统提示词条目与 IDE 同款，不带 type:message");
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["type"], "input_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["name"], "Bash");
        assert_eq!(serde_json::from_str::<Value>(input[2]["arguments"].as_str().unwrap()).unwrap()["command"], "ls");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["output"], "-rw a.txt");
        assert_eq!(input[4]["content"][0]["text"], "now summarize");

        let tools = built["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["parameters"]["properties"]["command"]["type"], "string");

        // metadata 三件套与 IDE 同形状
        assert_eq!(built["metadata"]["kiro:agent_mode"], "agent");
        assert!(built["metadata"]["kiro:conversation_id"].as_str().unwrap().starts_with("sess_"));
    }

    #[test]
    fn default_effort_applied_when_unspecified() {
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        assert_eq!(built["reasoning"]["effort"], crate::settings::default_effort());
        // 没写 effort 也没 schema 兜底 → 走默认档；不额外带 instructions
        assert!(built.get("instructions").is_none());
    }

    #[test]
    fn explicit_effort_respected_and_none_omits_reasoning() {
        let body = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "reasoning": { "effort": "LOW" },
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        assert_eq!(built["reasoning"]["effort"], "low");

        let disabled = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "reasoning": { "effort": "none" },
        });
        let built = build_responses_request(&disabled, "claude-opus-5.5", Some(ARN)).unwrap();
        assert!(built.get("reasoning").is_none(), "显式关思考不送 reasoning 块");

        let thinking_disabled = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "thinking": { "type": "disabled" },
        });
        let built = build_responses_request(&thinking_disabled, "claude-opus-5.5", Some(ARN)).unwrap();
        assert!(built.get("reasoning").is_none());
    }

    #[test]
    fn rejects_body_without_user_message() {
        let body = json!({ "messages": [{ "role": "assistant", "content": "hi" }] });
        let err = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap_err();
        assert!(err.contains("at least one user message"), "{err}");
    }

    // ── 工具往返配对审计 ──
    // 上游把 input items 翻译成 Bedrock Converse，toolResult 必须配得上前面的
    // toolUse；Codex 长会话压缩/中断后的孤儿 output、重复 call_id 都会稳定触发
    // 400 request_body_invalid（2026-12-08 事故）。

    /// 孤儿 function_call_output（找不到前置调用）必须折成 user 文本，不能原样下发。
    #[test]
    fn orphan_tool_output_is_folded_into_user_text() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "go" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_a", "name": "Bash", "input": { "command": "ls" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_a", "content": "a.txt" },
                    // call_a_2 的调用已被会话压缩丢掉，只剩输出 → 孤儿
                    { "type": "tool_result", "tool_use_id": "call_a_2", "content": "orphan output" },
                    { "type": "text", "text": "continue" }
                ]},
            ],
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        let input = built["input"].as_array().unwrap();
        let outputs: Vec<&Value> = input
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .collect();
        assert_eq!(outputs.len(), 1, "孤儿 output 不得下发，只留 call_a 的正常配对");
        assert_eq!(outputs[0]["call_id"], "call_a");
        // 孤儿内容折成 user 文本且保留
        let folded = input
            .iter()
            .filter_map(|item| item.get("content"))
            .filter_map(|c| c.as_array())
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .find(|t| t.contains("orphan output"))
            .expect("孤儿输出内容必须保留在折叠文本里");
        assert!(folded.contains("call_a_2"), "折叠文本要注明原 call_id: {folded}");
    }

    /// 重复 call_id：后出现的调用改写为新 id，并与它的 output 保持配对；
    /// 第一对保持原样。
    #[test]
    fn duplicate_call_ids_are_rewritten_and_paired() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "two turns" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_x", "name": "Read", "input": { "path": "1.txt" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_x", "content": "first" }
                ]},
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_x", "name": "Read", "input": { "path": "2.txt" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_x", "content": "second" }
                ]},
            ],
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        let input = built["input"].as_array().unwrap();
        let calls: Vec<String> = input
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
            .filter_map(|item| item.get("call_id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0], calls[1], "重复 call_id 必须改写成不同 id");
        let outs: Vec<String> = input
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .filter_map(|item| item.get("call_id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        assert_eq!(outs.len(), 2);
        // 配对关系按出现顺序一一对应：第一对用原 id，第二对用改写 id
        assert_eq!(calls, outs, "每个调用都要与它的输出按顺序配对");
        assert!(input.iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                && item.get("call_id").and_then(Value::as_str) == Some("call_x")
        }), "第一对保留原 id");
    }

    /// 新通道的 tool_result 文本必须与老路径同尺（6000 字符截断），
    /// 否则 Codex 长会话的超大工具输出会原样撑爆上游请求。
    #[test]
    fn tool_result_text_is_truncated_like_legacy_path() {
        let huge = "x".repeat(50_000);
        let body = json!({
            "messages": [
                { "role": "user", "content": "read" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_big", "name": "Read", "input": { "path": "big" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_big", "content": huge }
                ]},
            ],
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        let output = built["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .unwrap()["output"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(output.chars().count() < 10_000, "必须按 6000 字符截断: len={}", output.chars().count());
        assert!(output.contains("truncated"), "截断说明要保留");
    }

    /// 结构画像：400 诊断行的数据源，字段与计数要对得上。
    #[test]
    fn body_profile_reports_structure() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "go" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "call_a", "name": "Bash", "input": {} }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call_a", "content": "ok" }
                ]},
            ],
            "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }],
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        let profile = body_profile(&built);
        assert!(profile.contains("input_items=3"), "{profile}");
        assert!(profile.contains("types=[function_call:1,function_call_output:1,message:1]"), "{profile}");
        assert!(profile.contains("tools=1"), "{profile}");
        assert!(profile.contains("orphan_outputs=0"), "{profile}");
        assert!(profile.contains("bytes="), "{profile}");
    }

    #[test]
    fn converts_images_and_skips_thinking() {
        let body = json!({
            "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "what color" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } },
                { "type": "thinking", "thinking": "stale chain" },
            ]}],
        });
        let built = build_responses_request(&body, "claude-opus-5.5", Some(ARN)).unwrap();
        let content = built["input"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/png;base64,AAAA");
    }

    fn frame_types(events: &[KiroEvent]) -> Vec<String> {
        events.iter().map(|e| e.event_type.clone()).collect()
    }

    #[test]
    fn translates_text_and_reasoning_deltas() {
        let mut tools = HashMap::new();
        let mut saw_delta = std::collections::HashSet::new();
        let events = [
            json!({ "type": "response.created", "response": {} }),
            json!({ "type": "response.in_progress", "response": {} }),
            json!({ "type": "response.reasoning_text.delta", "delta": "先想" }),
            json!({ "type": "response.output_item.added", "item": { "id": "m1", "type": "message" } }),
            json!({ "type": "response.output_text.delta", "delta": "Hello" }),
            json!({ "type": "response.output_text.delta", "delta": " world" }),
            json!({ "type": "response.output_item.done", "item": { "id": "m1", "type": "message" } }),
            json!({ "type": "response.completed", "response": { "output": [{ "type": "message" }] } }),
        ]
        .iter()
        .flat_map(|e| translate_response_event(e, &mut tools, &mut saw_delta))
        .collect::<Vec<_>>();

        assert_eq!(
            frame_types(&events),
            vec![
                "reasoningContentEvent",
                "assistantResponseEvent",
                "assistantResponseEvent",
                "metadataEvent",
            ]
        );
        assert_eq!(events[0].payload["text"], "先想");
        assert_eq!(events[1].payload["content"], "Hello");
        // 无 function_call → END_TURN
        assert_eq!(events[3].payload["stopReason"], "END_TURN");
    }

    #[test]
    fn translates_tool_call_streaming_and_stop() {
        let mut tools = HashMap::new();
        let mut saw_delta = std::collections::HashSet::new();
        let events = [
            json!({ "type": "response.output_item.added",
                    "item": { "id": "fc1", "type": "function_call", "call_id": "call_9", "name": "Bash" } }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc1", "delta": "{\"cmd" }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc1", "delta": "\":1}" }),
            json!({ "type": "response.output_item.done",
                    "item": { "id": "fc1", "type": "function_call", "call_id": "call_9", "name": "Bash", "arguments": "{\"cmd\":1}" } }),
            json!({ "type": "response.completed", "response": { "output": [{ "type": "function_call" }] } }),
        ]
        .iter()
        .flat_map(|e| translate_response_event(e, &mut tools, &mut saw_delta))
        .collect::<Vec<_>>();

        assert_eq!(
            frame_types(&events),
            vec!["toolUseEvent", "toolUseEvent", "toolUseEvent", "toolUseEvent", "metadataEvent"]
        );
        // 开块：id + 名字
        assert_eq!(events[0].payload["toolUseId"], "call_9");
        assert_eq!(events[0].payload["name"], "Bash");
        assert_eq!(events[0].payload["stop"], false);
        // 字符串增量（追加语义）
        assert_eq!(events[1].payload["input"], "{\"cmd");
        // 收口：已增量过 → 不重发全量 input
        assert_eq!(events[3].payload["toolUseId"], "call_9");
        assert_eq!(events[3].payload["stop"], true);
        assert!(events[3].payload.get("input").is_none(), "增量过的调用收口不得重发 input");
        assert_eq!(events[4].payload["stopReason"], "TOOL_USE");
    }

    #[test]
    fn tool_call_without_deltas_uses_object_input_on_stop() {
        let mut tools = HashMap::new();
        let mut saw_delta = std::collections::HashSet::new();
        let events = [
            json!({ "type": "response.output_item.added",
                    "item": { "id": "fc1", "type": "function_call", "call_id": "call_1", "name": "Read" } }),
            json!({ "type": "response.output_item.done",
                    "item": { "id": "fc1", "type": "function_call", "call_id": "call_1", "name": "Read", "arguments": "{\"path\":\"a.txt\"}" } }),
        ]
        .iter()
        .flat_map(|e| translate_response_event(e, &mut tools, &mut saw_delta))
        .collect::<Vec<_>>();

        assert_eq!(frame_types(&events), vec!["toolUseEvent", "toolUseEvent"]);
        assert!(events[1].payload["input"].is_object(), "没增量过 → 对象 input 一次落定");
        assert_eq!(events[1].payload["input"]["path"], "a.txt");
    }

    #[test]
    fn failure_events_surface_as_upstream_error() {
        let mut tools = HashMap::new();
        let mut saw_delta = std::collections::HashSet::new();
        let failed = json!({ "type": "response.failed",
                             "response": { "error": { "message": "boom upstream" } } });
        let events = translate_response_event(&failed, &mut tools, &mut saw_delta);
        assert_eq!(frame_types(&events), vec!["responsesUpstreamError"]);
        assert_eq!(events[0].payload["message"], "boom upstream");

        let top_level = json!({ "type": "error", "message": "stream died" });
        let events = translate_response_event(&top_level, &mut tools, &mut saw_delta);
        assert_eq!(events[0].payload["message"], "stream died");
    }

    #[test]
    fn incomplete_maps_max_output_tokens() {
        let mut tools = HashMap::new();
        let mut saw_delta = std::collections::HashSet::new();
        let event = json!({ "type": "response.incomplete",
                            "response": { "incomplete_details": { "reason": "max_output_tokens" } } });
        let events = translate_response_event(&event, &mut tools, &mut saw_delta);
        assert_eq!(events[0].payload["stopReason"], "MAX_TOKENS");
    }

    fn adapter_frames(input: &str) -> Vec<u8> {
        let mut adapter = ResponsesEventAdapter::new(Cursor::new(input.as_bytes().to_vec()));
        let mut out = Vec::new();
        adapter.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn adapter_converts_sse_to_eventstream_frames() {
        let sse = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc1\",\"type\":\"function_call\",\"call_id\":\"call_9\",\"name\":\"Bash\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc1\",\"delta\":\"{\\\"a\\\":1}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"fc1\",\"type\":\"function_call\",\"call_id\":\"call_9\",\"arguments\":\"{\\\"a\\\":1}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\"}]}}\n\n",
        );
        let events = crate::kiro::eventstream::parse_event_stream_checked(&adapter_frames(sse)).unwrap();
        assert_eq!(
            frame_types(&events),
            vec!["toolUseEvent", "toolUseEvent", "toolUseEvent", "metadataEvent"]
        );
        assert_eq!(events[0].payload["toolUseId"], "call_9");
        assert_eq!(events[1].payload["input"], "{\"a\":1}");
        assert_eq!(events[2].payload["stop"], true);
        assert_eq!(events[3].payload["stopReason"], "TOOL_USE");
    }

    #[test]
    fn adapter_handles_chunk_boundaries_inside_sse_frames() {
        let sse = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"he\\nllo\"}\n\n";
        let bytes = sse.as_bytes();
        let mut adapter = ResponsesEventAdapter::new(Cursor::new(bytes.to_vec()));
        let mut out = Vec::new();
        // 一次只读 7 字节，模拟上游分片
        let mut buf = [0u8; 7];
        loop {
            let n = adapter.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let events = crate::kiro::eventstream::parse_event_stream_checked(&out).unwrap();
        assert_eq!(frame_types(&events), vec!["assistantResponseEvent"]);
        assert_eq!(events[0].payload["content"], "he\nllo");
    }

    #[test]
    fn adapter_surfaces_failure_as_read_error() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\"}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"model_not_found\"}}}\n\n",
        );
        let mut adapter = ResponsesEventAdapter::new(Cursor::new(sse.as_bytes().to_vec()));
        let mut buf = [0u8; 4096];
        // created 被丢弃，failed 转读错误
        let err = adapter.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("model_not_found"), "{err}");
    }

    #[test]
    fn error_message_extraction_prefers_error_object() {
        assert_eq!(
            responses_error_message(r#"{"error":{"message":"systemPrompt field is not enabled","type":"invalid_request"}}"#),
            "systemPrompt field is not enabled"
        );
        assert_eq!(responses_error_message(r#"{"reason":"INVALID_MODEL_ID"}"#), "INVALID_MODEL_ID");
        assert_eq!(responses_error_message("plain text"), "plain text");
    }

    #[test]
    fn parse_responses_sse_skips_done_sentinel_and_garbage() {
        let text = "data: {\"type\":\"response.created\"}\n\ndata: [DONE]\n\ndata: not-json\n\n";
        let events = parse_responses_sse(text);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "response.created");
    }
}
