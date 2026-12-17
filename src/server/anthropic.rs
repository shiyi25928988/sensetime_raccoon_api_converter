use crate::app::AppState;
use crate::logbuf::RequestLog;
use crate::logx;
use crate::server::chat::{dispatch, finalize_log};
use axum::body::{Body, Bytes as BodyBytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes as RawBytes, BytesMut};
use futures_util::stream::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Anthropic 请求里没有 max_tokens 时的兜底值。
const DEFAULT_MAX_TOKENS: i64 = 4096;

/// POST /v1/messages —— Anthropic Messages API 兼容端点。
///
/// 上游小浣熊网关是 OpenAI 形状，所以这里做双向翻译：
/// 请求 Anthropic → OpenAI，响应 OpenAI → Anthropic（流式则转成 Anthropic 事件流）。
/// 选号 / 重试 / 冷却 / 错误信封与 /v1/chat/completions 共用 dispatch()。
pub async fn handle_messages(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: BodyBytes,
) -> Result<Response, crate::server::ApiError> {
    let cooldown = st.cfg.accounts.cooldown_seconds;

    // 本端点所有错误都用 Anthropic 信封渲染（而不是 OpenAI 的 error.message）。
    if let Err(e) = crate::server::check_v1_auth(&st, &headers) {
        return Ok(error_response(&e, cooldown));
    }

    // 兼容 Windows 下用 Set-Content -Encoding UTF8 生成的 JSON（带 BOM）。
    let bytes: &[u8] = &body;
    let bytes = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        bytes
    };
    let raw: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            let err = crate::server::ApiError::bad_request(
                format!("请求体不是合法 JSON：{}", e),
                "invalid_json",
            );
            return Ok(error_response(&err, cooldown));
        }
    };
    let obj = match raw.as_object() {
        Some(o) => o,
        None => {
            let err =
                crate::server::ApiError::bad_request("请求体必须是 JSON 对象", "invalid_json");
            return Ok(error_response(&err, cooldown));
        }
    };

    // 模型：缺省回填默认模型。
    let mut client_model = obj
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    if client_model.is_empty() {
        client_model = st.cfg.models.default.clone();
    }

    // 模型校验：与 OpenAI 端点一致（目录为空时跳过校验）。
    if st.cfg.models.validate == "catalog" {
        if st.catalog.count().await > 0 && !st.catalog.has(&client_model).await {
            let err = crate::server::ApiError::bad_request(
                format!("未知模型 {}，可用模型见 /v1/models", client_model),
                "model_not_found",
            );
            return Ok(error_response(&err, cooldown));
        }
    }

    let (upstream_body, stream) = match anthropic_to_openai(obj, &client_model) {
        Ok(v) => v,
        Err(e) => return Ok(error_response(&e, cooldown)),
    };

    let entry = Arc::new(Mutex::new(RequestLog {
        time: now_rfc3339(),
        method: "POST".into(),
        path: "/v1/messages".into(),
        model: client_model.clone(),
        client_model: client_model.clone(),
        account: String::new(),
        status: 0,
        stream,
        duration_ms: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        reasoning_tokens: 0,
        error: String::new(),
    }));
    let started = Instant::now();

    // /v1/messages 请求体没有 user 字段，session id 只认 X-Session-Id 请求头。
    let session_id = crate::server::session_id(&headers, &[]);
    match dispatch(&st, upstream_body, &entry, &client_model, session_id.as_deref()).await {
        Ok(dispatched) => {
            let status = dispatched.resp.status();
            {
                let mut g = entry.lock().unwrap();
                g.status = status.as_u16();
                g.account = dispatched.account.clone();
            }
            if stream {
                Ok(forward_anthropic_stream(&st, dispatched.resp, &entry, &client_model, started).await)
            } else {
                Ok(forward_anthropic_json(&st, dispatched.resp, &entry, &client_model).await)
            }
        }
        Err(e) => {
            finalize_log(&st, &entry, started, Some(e.to_string()));
            // 错误信封按 Anthropic 形状渲染（而不是 OpenAI 的 error.message）。
            Ok(error_response(&e, st.cfg.accounts.cooldown_seconds))
        }
    }
}

/// Anthropic 错误信封：{"type":"error","error":{"type":...,"message":...}}
fn error_response(err: &crate::server::ApiError, cooldown_seconds: u64) -> Response {
    let etype = match err.kind.as_str() {
        "authentication_error" => "authentication_error",
        "permission_error" => "permission_error",
        "invalid_request_error" => "invalid_request_error",
        "not_found_error" => "not_found_error",
        "rate_limit_error" => "rate_limit_error",
        _ => "api_error",
    };
    let body = json!({
        "type": "error",
        "error": { "type": etype, "message": err.message },
    });
    let mut resp = (err.status, axum::Json(body)).into_response();
    if err.status == StatusCode::TOO_MANY_REQUESTS {
        if let Ok(v) = cooldown_seconds.to_string().parse() {
            resp.headers_mut().insert("retry-after", v);
        }
    }
    resp
}

// ---------------------------------------------------------------- 请求转换

/// Anthropic 请求 → OpenAI 请求体（上游形状）。
fn anthropic_to_openai(
    obj: &Map<String, Value>,
    model: &str,
) -> Result<(Vec<u8>, bool), crate::server::ApiError> {
    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    let stream = obj.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    out.insert("stream".into(), json!(stream));

    let mut messages: Vec<Value> = Vec::new();
    // 记录 tool_use 的 id，给没有 tool_use_id 的 tool_result 兜底配对
    let mut tool_ids = ToolIdTracker::default();

    // system：字符串或块数组，都转成一条 system 消息。
    if let Some(sys) = obj.get("system") {
        let text = blocks_to_text(sys);
        if !text.trim().is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }

    // messages：content 支持字符串与块数组（text / image / tool_use / tool_result / document）。
    if let Some(list) = obj.get("messages").and_then(|m| m.as_array()) {
        for m in list {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            match m.get("content") {
                Some(Value::String(s)) => {
                    messages.push(json!({ "role": role, "content": s }));
                }
                Some(Value::Array(blocks)) => {
                    let conv = convert_blocks(blocks, &mut tool_ids);
                    for tr in conv.tool_results {
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tr.id,
                            "content": tr.text,
                        }));
                    }
                    if conv.parts.is_empty() && conv.tool_calls.is_empty() {
                        continue;
                    }
                    let mut msg = Map::new();
                    msg.insert("role".into(), json!(role));
                    if !conv.parts.is_empty() {
                        msg.insert("content".into(), Value::Array(conv.parts));
                    }
                    if !conv.tool_calls.is_empty() {
                        msg.insert("tool_calls".into(), Value::Array(conv.tool_calls));
                    }
                    messages.push(Value::Object(msg));
                }
                _ => {}
            }
        }
    }
    out.insert("messages".into(), Value::Array(messages));

    out.insert(
        "max_tokens".into(),
        json!(obj
            .get("max_tokens")
            .and_then(|m| m.as_i64())
            .unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    for k in ["temperature", "top_p", "user"] {
        if let Some(v) = obj.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    // stop_sequences → stop
    if let Some(s) = obj.get("stop_sequences") {
        out.insert("stop".into(), s.clone());
    }

    // tools：Anthropic 的 input_schema → OpenAI 的 parameters
    if let Some(tools) = obj.get("tools").and_then(|t| t.as_array()) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(|n| n.as_str())?;
                let mut f = Map::new();
                f.insert("name".into(), json!(name));
                if let Some(d) = t.get("description") {
                    f.insert("description".into(), d.clone());
                }
                if let Some(s) = t.get("input_schema") {
                    f.insert("parameters".into(), s.clone());
                }
                Some(json!({ "type": "function", "function": Value::Object(f) }))
            })
            .collect();
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    // tool_choice：auto / any / tool
    if let Some(tc) = obj.get("tool_choice") {
        let mapped = match tc.get("type").and_then(|t| t.as_str()) {
            Some("any") => json!("required"),
            Some("none") => json!("none"),
            Some("tool") => json!({
                "type": "function",
                "function": { "name": tc.get("name").and_then(|n| n.as_str()).unwrap_or("") },
            }),
            _ => json!("auto"),
        };
        out.insert("tool_choice".into(), mapped);
    }

    let bytes = serde_json::to_vec(&Value::Object(out)).map_err(|e| {
        crate::server::ApiError::internal(format!("序列化请求体失败：{}", e), "serialize_failed")
    })?;
    Ok((bytes, stream))
}

/// 把 system 字段（字符串或块数组）压成纯文本。
fn blocks_to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

struct ConvertedBlocks {
    /// OpenAI content 数组
    parts: Vec<Value>,
    /// OpenAI tool_calls 数组
    tool_calls: Vec<Value>,
    /// tool_result 块（要拆成独立的 role=tool 消息）
    tool_results: Vec<ToolResult>,
}

struct ToolResult {
    id: String,
    text: String,
}

/// 记录本次请求里出现过的 tool_use id。
///
/// 客户端正常会回传 tool_use_id；万一缺失，就按出现顺序对上前面那个 tool_use，
/// 避免 tool_call_id 为空导致上游直接报错、整轮对话失败。
#[derive(Default)]
struct ToolIdTracker {
    pending: Vec<String>,
}

impl ToolIdTracker {
    fn push(&mut self, id: String) {
        self.pending.push(id);
    }
    /// 取一个还没配对上的 tool_use id。
    fn take(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            None
        } else {
            Some(self.pending.remove(0))
        }
    }
    /// 去掉已经配对上的 id。
    fn remove(&mut self, id: &str) {
        self.pending.retain(|x| x != id);
    }
}

/// Anthropic content 块 → OpenAI content / tool_calls。
fn convert_blocks(blocks: &[Value], tool_ids: &mut ToolIdTracker) -> ConvertedBlocks {
    let mut out = ConvertedBlocks {
        parts: Vec::new(),
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
    };
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()).unwrap_or("text") {
            "text" => {
                let text = b.get("text").and_then(|t| t.as_str()).unwrap_or("");
                if !text.is_empty() {
                    out.parts.push(json!({ "type": "text", "text": text }));
                }
            }
            "image" => {
                if let Some(part) = image_to_openai(b) {
                    out.parts.push(part);
                }
            }
            "document" => {
                out.parts.push(json!({
                    "type": "text",
                    "text": "[文档]",
                }));
            }
            "tool_use" => {
                let mut id = b.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                if id.is_empty() {
                    // 客户端没给 id：自己补一个，好让后面的 tool_result 能对上
                    id = format!("call_{}", unique_hex(24));
                    logx::warn(&format!(
                        "[anthropic] 收到没有 id 的 tool_use，已生成 {}",
                        id
                    ));
                }
                tool_ids.push(id.clone());
                let name = b.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let input = b.get("input").cloned().unwrap_or(Value::Null);
                out.tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    },
                }));
            }
            "tool_result" => {
                let mut id = b
                    .get("tool_use_id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() {
                    // tool_result 没有 tool_use_id：按顺序对上前面那个 tool_use
                    id = tool_ids
                        .take()
                        .unwrap_or_else(|| format!("call_{}", unique_hex(24)));
                } else {
                    tool_ids.remove(&id);
                }
                let text = match b.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                out.tool_results.push(ToolResult { id, text });
            }
            // thinking / redacted_thinking 等暂不处理
            _ => {}
        }
    }
    out
}

/// Anthropic image 块 → OpenAI image_url。
fn image_to_openai(b: &Value) -> Option<Value> {
    let src = b.get("source")?;
    match src.get("type").and_then(|t| t.as_str()) {
        Some("base64") => {
            let media = src.get("media_type").and_then(|m| m.as_str()).unwrap_or("image/png");
            let data = src.get("data").and_then(|d| d.as_str()).unwrap_or("");
            Some(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", media, data) },
            }))
        }
        Some("url") => {
            let url = src.get("url").and_then(|u| u.as_str()).unwrap_or("");
            Some(json!({
                "type": "image_url",
                "image_url": { "url": url },
            }))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- 响应转换

/// 非流式：OpenAI 响应 → Anthropic message。
async fn forward_anthropic_json(
    st: &AppState,
    resp: reqwest::Response,
    entry: &Arc<Mutex<RequestLog>>,
    client_model: &str,
) -> Response {
    let status = resp.status();
    let data = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            let err = crate::server::ApiError::bad_gateway(
                format!("读取上游响应失败：{}", e),
                "upstream_read_error",
            );
            {
                let mut g = entry.lock().unwrap();
                g.status = StatusCode::BAD_GATEWAY.as_u16();
                g.error = format!("读取上游响应失败：{}", e);
            }
            return error_response(&err, st.cfg.accounts.cooldown_seconds);
        }
    };
    let (p, c) = extract_usage(&data);
    {
        let mut g = entry.lock().unwrap();
        g.prompt_tokens = p;
        g.completion_tokens = c;
        g.status = status.as_u16();
    }
    let out = openai_to_anthropic(&data, client_model);
    let body = serde_json::to_vec(&out).unwrap_or_default();
    let (model, account) = {
        let g = entry.lock().unwrap();
        (g.model.clone(), g.account.clone())
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header("x-xhx-model", model)
        .header("x-xhx-account", account)
        .body(Body::from(body))
        .unwrap()
}

/// OpenAI 响应体 → Anthropic message 对象。
fn openai_to_anthropic(data: &[u8], client_model: &str) -> Value {
    let v: Value = serde_json::from_slice(data).unwrap_or(Value::Null);
    let choice = v.get("choices").and_then(|c| c.get(0)).cloned().unwrap_or(Value::Null);
    let msg = choice.get("message").cloned().unwrap_or(Value::Null);

    let mut content: Vec<Value> = Vec::new();
    match msg.get("content") {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                content.push(json!({ "type": "text", "text": s }));
            }
        }
        Some(Value::Array(items)) => {
            for it in items {
                if it.get("type").and_then(|t| t.as_str()) == Some("text") {
                    let t = it.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    if !t.is_empty() {
                        content.push(json!({ "type": "text", "text": t }));
                    }
                }
            }
        }
        _ => {}
    }
    let mut has_tool_calls = false;
    if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let f = tc.get("function").cloned().unwrap_or(Value::Null);
            let mut id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                // 上游没给 id 时自己补一个：客户端靠 id 把 tool_result 关联回来
                id = format!("toolu_{}", unique_hex(24));
            }
            has_tool_calls = true;
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": f.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                "input": parse_arguments(f.get("arguments")),
            }));
        }
    }

    let stop_reason = match choice.get("finish_reason").and_then(|f| f.as_str()) {
        Some("length") => "max_tokens",
        Some("tool_calls") | Some("function_call") => "tool_use",
        Some("content_filter") => "end_turn",
        _ => "end_turn",
    };
    // 只要有工具调用，结束原因必须是 tool_use，客户端据此决定要不要执行工具
    let stop_reason = if has_tool_calls { "tool_use" } else { stop_reason };
    let (p, c) = extract_usage(data);
    let msg_id = assistant_msg_id(v.get("id").and_then(|i| i.as_str()));
    json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": client_model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": { "input_tokens": p, "output_tokens": c },
    })
}

/// OpenAI tool_calls.arguments（JSON 字符串）→ Anthropic input（必须是对象）。
fn parse_arguments(args: Option<&Value>) -> Value {
    let parsed = match args {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    // 客户端要求 tool_use.input 是对象，解析失败时给空对象而不是 null
    if parsed.is_object() {
        parsed
    } else {
        Value::Object(Map::new())
    }
}

/// 从 OpenAI 响应里取 usage（prompt_tokens / completion_tokens）。
fn extract_usage(data: &[u8]) -> (i64, i64) {
    let v: Value = match serde_json::from_slice(data) {
        Ok(v) => v,
        Err(_) => return (0, 0),
    };
    let u = match v.get("usage") {
        Some(u) => u,
        None => return (0, 0),
    };
    let p = u.get("prompt_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let c = u.get("completion_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    (p, c)
}

// ---------------------------------------------------------------- 流式转换

/// 流式过程中的内容块类型。
#[derive(Clone, Copy, PartialEq)]
enum BlockKind {
    Text,
    Tool,
}

/// 流式过程中的一个内容块。
///
/// 关键点：上游 OpenAI 的 tool_calls 是「按 index 增量下发」的，同一个工具调用会被拆成
/// 多个分片（第一个分片带 id 与 name，后面的分片只带 arguments 增量）。
/// Anthropic 协议要求一个工具调用对应**一个** tool_use 内容块，所以这里必须按上游 index
/// 归并；否则客户端会收到一串空 id、空 name 的 tool_use 块，参数 JSON 也被切碎，
/// 客户端解析失败后整轮会话历史就写不进去（客户端提示「会话历史无法安全更新」）。
struct BlockState {
    kind: BlockKind,
    /// 发给客户端的 Anthropic content_block index（下发 content_block_start 时才分配）
    index: i64,
    /// 上游 OpenAI tool_calls[].index（只有工具块有）
    upstream_index: i64,
    /// 工具块：tool_use id 与函数名
    id: String,
    name: String,
    /// 工具块：累积起来的参数 JSON
    args: String,
    /// 是否已经发过 content_block_start
    started: bool,
}

struct AnthropicSse {
    inner: Pin<Box<dyn Stream<Item = Result<RawBytes, reqwest::Error>> + Send>>,
    pending: BytesMut,
    model: String,
    msg_id: String,
    started: bool,
    /// 已经开过的内容块（文本块与工具块都在这里）
    blocks: Vec<BlockState>,
    /// 当前还开着的块在 blocks 里的下标
    open_block: Option<usize>,
    /// 下一个要分配的 Anthropic content_block index
    next_index: i64,
    input_tokens: i64,
    output_tokens: i64,
    stop_reason: Option<String>,
    finished: bool,
    /// 收尾事件（message_delta / message_stop）是否已经发过
    closed: bool,
    entry: Arc<Mutex<RequestLog>>,
    logs: Arc<crate::logbuf::LogBuffer>,
    started_at: Instant,
}

impl AnthropicSse {
    /// 关闭当前开着的块（发 content_block_stop）。
    fn close_open_block(&mut self, out: &mut Vec<u8>) {
        if let Some(i) = self.open_block.take() {
            let index = self.blocks[i].index;
            out.extend(sse_event(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": index }),
            ));
        }
    }

    /// 打开一个文本块（先关掉上一个块）。
    fn open_text_block(&mut self, out: &mut Vec<u8>) -> usize {
        self.close_open_block(out);
        let index = self.next_index;
        self.next_index += 1;
        self.blocks.push(BlockState {
            kind: BlockKind::Text,
            index,
            upstream_index: -1,
            id: String::new(),
            name: String::new(),
            args: String::new(),
            started: true,
        });
        out.extend(sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": { "type": "text", "text": "" },
            }),
        ));
        self.open_block = Some(self.blocks.len() - 1);
        self.blocks.len() - 1
    }

    /// 打开一个已经存在的工具块（先关掉上一个块）。
    fn open_tool_block(&mut self, pos: usize, out: &mut Vec<u8>) {
        self.close_open_block(out);
        let index = self.next_index;
        self.next_index += 1;
        self.blocks[pos].index = index;
        self.blocks[pos].started = true;
        let id = self.blocks[pos].id.clone();
        let name = self.blocks[pos].name.clone();
        let content_block = json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": {},
        });
        out.extend(sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": content_block,
            }),
        ));
        self.open_block = Some(pos);
    }

    /// 把还没下发的工具块补发出去（上游漏发 id 或 name 时兜底）。
    fn flush_pending_tools(&mut self, out: &mut Vec<u8>) {
        let pending: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.kind == BlockKind::Tool && !b.started)
            .map(|(i, _)| i)
            .collect();
        for pos in pending {
            if self.blocks[pos].id.is_empty() {
                self.blocks[pos].id = format!("toolu_{}", unique_hex(24));
            }
            if self.blocks[pos].name.is_empty() {
                self.blocks[pos].name = "unknown_tool".to_string();
                logx::warn("[anthropic] 上游工具调用缺少 name，已用 unknown_tool 兜底");
            }
            self.open_tool_block(pos, out);
            let args = self.blocks[pos].args.clone();
            if !args.is_empty() {
                let index = self.blocks[pos].index;
                out.extend(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "input_json_delta", "partial_json": args },
                    }),
                ));
            }
        }
    }
}

/// 流式：上游 OpenAI SSE → Anthropic 事件流。
async fn forward_anthropic_stream(
    st: &AppState,
    resp: reqwest::Response,
    entry: &Arc<Mutex<RequestLog>>,
    client_model: &str,
    started: Instant,
) -> Response {
    let status = resp.status();
    let account = entry.lock().unwrap().account.clone();
    let state = AnthropicSse {
        inner: Box::pin(resp.bytes_stream()),
        pending: BytesMut::new(),
        model: client_model.to_string(),
        msg_id: String::new(),
        started: false,
        blocks: Vec::new(),
        open_block: None,
        next_index: 0,
        input_tokens: 0,
        output_tokens: 0,
        stop_reason: None,
        finished: false,
        closed: false,
        entry: entry.clone(),
        logs: st.logs.clone(),
        started_at: started,
    };
    let stream = futures_util::stream::unfold(state, |mut stt| async move {
        loop {
            // 优先取出一整行。
            if let Some(pos) = stt.pending.iter().position(|b| *b == b'\n') {
                let line = stt.pending.split_to(pos + 1);
                let out = handle_sse_line(&mut stt, &line);
                if !out.is_empty() {
                    return Some((Ok::<RawBytes, std::io::Error>(out.into()), stt));
                }
                continue;
            }
            if stt.finished {
                // 上游结束：处理最后一点残留数据，补齐收尾事件后落日志。
                let mut out = Vec::new();
                if !stt.pending.is_empty() {
                    let leftover: Vec<u8> = stt.pending.split().to_vec();
                    stt.pending = BytesMut::new();
                    out.extend(handle_sse_line(&mut stt, &leftover));
                }
                out.extend(closing_events(&mut stt));
                if !out.is_empty() {
                    return Some((Ok(out.into()), stt));
                }
                log_stream_done(&stt);
                return None;
            }
            match stt.inner.next().await {
                Some(Ok(chunk)) => stt.pending.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    logx::warn(&format!("[anthropic] 上游流中断：{}", e));
                    {
                        let mut g = stt.entry.lock().unwrap();
                        g.error = format!("上游流中断：{}", e);
                    }
                    stt.finished = true;
                }
                None => stt.finished = true,
            }
        }
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .header("x-xhx-model", client_model)
        .header("x-xhx-account", account)
        .body(Body::from_stream(stream))
        .unwrap()
}

/// 处理一行上游 SSE，返回要发给客户端的字节（可能为空）。
fn handle_sse_line(st: &mut AnthropicSse, line: &[u8]) -> Vec<u8> {
    // 已经收尾了就不再产生内容事件
    if st.closed {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(line);
    let trimmed = text.trim();
    if !trimmed.starts_with("data:") {
        return Vec::new();
    }
    let payload = trimmed.trim_start_matches("data:").trim();
    if payload.is_empty() {
        return Vec::new();
    }
    if payload == "[DONE]" {
        let out = closing_events(st);
        st.finished = true;
        return out;
    }
    let v: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();

    // 首个分片：先发 message_start。
    if !st.started {
        st.started = true;
        if st.msg_id.is_empty() {
            st.msg_id = assistant_msg_id(v.get("id").and_then(|i| i.as_str()));
        }
        out.extend(sse_event(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": st.msg_id,
                    "type": "message",
                    "role": "assistant",
                    "model": st.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": { "input_tokens": st.input_tokens, "output_tokens": 0 },
                },
            }),
        ));
    }

    // usage
    if let Some(u) = v.get("usage") {
        if let Some(p) = u.get("prompt_tokens").and_then(|x| x.as_i64()) {
            st.input_tokens = p;
        }
        if let Some(c) = u.get("completion_tokens").and_then(|x| x.as_i64()) {
            st.output_tokens = c;
        }
    }

    let choice = v.get("choices").and_then(|c| c.get(0)).cloned().unwrap_or(Value::Null);
    let delta = choice.get("delta").cloned().unwrap_or(Value::Null);

    // 文本增量
    if let Some(Value::String(s)) = delta.get("content") {
        if !s.is_empty() {
            // 当前开着的不是文本块时，先把挂起的工具块发完再开文本块，保证块顺序
            let open_is_text = st.open_block.map(|i| st.blocks[i].kind) == Some(BlockKind::Text);
            if !open_is_text {
                st.flush_pending_tools(&mut out);
                st.open_text_block(&mut out);
            }
            let index = st.blocks[st.open_block.unwrap()].index;
            out.extend(sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "text_delta", "text": s },
                }),
            ));
        }
    }

    // 工具调用增量：按上游 index 归并成同一个 Anthropic tool_use 块
    if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let f = tc.get("function").cloned().unwrap_or(Value::Null);
            let upstream_index = tc.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
            let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let args = f.get("arguments").and_then(|a| a.as_str()).unwrap_or("").to_string();

            // 找到（或新建）这个上游 index 对应的工具块
            let pos = match st
                .blocks
                .iter()
                .position(|b| b.kind == BlockKind::Tool && b.upstream_index == upstream_index)
            {
                Some(p) => p,
                None => {
                    st.blocks.push(BlockState {
                        kind: BlockKind::Tool,
                        index: -1,
                        upstream_index,
                        id: String::new(),
                        name: String::new(),
                        args: String::new(),
                        started: false,
                    });
                    st.blocks.len() - 1
                }
            };
            if !id.is_empty() {
                st.blocks[pos].id = id;
            }
            if !name.is_empty() {
                st.blocks[pos].name = name;
            }
            st.blocks[pos].args.push_str(&args);

            if st.blocks[pos].started {
                // 块已经在流里了：只补参数增量
                if !args.is_empty() {
                    let index = st.blocks[pos].index;
                    out.extend(sse_event(
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "input_json_delta", "partial_json": args },
                        }),
                    ));
                }
            } else if !st.blocks[pos].id.is_empty() && !st.blocks[pos].name.is_empty() {
                // 第一次拿到 id 与 name：开块，并把已累积的参数一次性发出去
                st.open_tool_block(pos, &mut out);
                let buffered = st.blocks[pos].args.clone();
                if !buffered.is_empty() {
                    let index = st.blocks[pos].index;
                    out.extend(sse_event(
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "input_json_delta", "partial_json": buffered },
                        }),
                    ));
                }
            }
        }
    }

    // 结束原因
    if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
        st.stop_reason = Some(match fr {
            "length" => "max_tokens".to_string(),
            "tool_calls" | "function_call" => "tool_use".to_string(),
            _ => "end_turn".to_string(),
        });
        // 只要有工具块，结束原因必须是 tool_use，客户端据此决定要不要执行工具
        if st.blocks.iter().any(|b| b.kind == BlockKind::Tool) {
            st.stop_reason = Some("tool_use".to_string());
        }
        // 这里不收尾：上游的 usage 分片在 finish_reason 之后才到，
        // 等 [DONE] 或连接结束时再发 message_delta，客户端拿到的 token 数才准。
    }
    out
}

/// 收尾事件：补齐没下发的块 → content_block_stop → message_delta → message_stop。
fn closing_events(st: &mut AnthropicSse) -> Vec<u8> {
    // 收尾事件只发一次，避免客户端收到重复的 message_stop
    if st.closed {
        return Vec::new();
    }
    st.closed = true;
    let mut out = Vec::new();
    st.flush_pending_tools(&mut out);
    st.close_open_block(&mut out);
    out.extend(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": st.stop_reason.clone().unwrap_or_else(|| "end_turn".into()),
                "stop_sequence": Value::Null,
            },
            "usage": { "output_tokens": st.output_tokens, "input_tokens": st.input_tokens },
        }),
    ));
    out.extend(sse_event("message_stop", &json!({ "type": "message_stop" })));
    out
}

/// SSE 事件：event 行 + data 行。
fn sse_event(event: &str, data: &Value) -> Vec<u8> {
    let mut s = String::with_capacity(256);
    s.push_str("event: ");
    s.push_str(event);
    s.push('\n');
    s.push_str("data: ");
    s.push_str(&serde_json::to_string(data).unwrap_or_default());
    s.push_str("\n\n");
    s.into_bytes()
}

/// 流结束后写一条请求日志。
fn log_stream_done(st: &AnthropicSse) {
    let snapshot = {
        let mut g = st.entry.lock().unwrap();
        g.prompt_tokens = st.input_tokens;
        g.completion_tokens = st.output_tokens;
        g.duration_ms = st.started_at.elapsed().as_millis() as i64;
        g.clone()
    };
    st.logs.add(snapshot.clone());
    if st.logs.access_enabled() {
        logx::info(&format!(
            "[access] POST /v1/messages model={} account={} status={} stream=true duration_ms={} prompt={} completion={} error={}",
            snapshot.client_model,
            crate::account::mask_id(&snapshot.account),
            snapshot.status,
            snapshot.duration_ms,
            snapshot.prompt_tokens,
            snapshot.completion_tokens,
            snapshot.error
        ));
    }
}

/// 生成一段随机十六进制串（用于兜底 id），同一进程内不会重复。
fn unique_hex(len: usize) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut seed = now ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    seed |= 1;
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.push(std::char::from_digit((seed % 16) as u32, 16).unwrap_or('0'));
    }
    out
}

/// 助手消息 id：优先沿用上游 id（上游每次请求都不同），缺失时自己生成唯一值。
///
/// id 必须每轮不同：客户端把消息 id 写进会话历史的身份向量，
/// 重复的 id 会让客户端判定「历史无法安全更新」而直接失败。
fn assistant_msg_id(upstream: Option<&str>) -> String {
    match upstream {
        Some(s) => {
            let s = s.trim().trim_start_matches("chatcmpl-");
            if s.is_empty() {
                format!("msg_{}", unique_hex(24))
            } else {
                format!("msg_{}", s)
            }
        }
        None => format!("msg_{}", unique_hex(24)),
    }
}

/// RFC3339 时间戳（本地时区）。
fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
