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

    match dispatch(&st, upstream_body, &entry, &client_model).await {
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
                    let conv = convert_blocks(blocks);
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

/// Anthropic content 块 → OpenAI content / tool_calls。
fn convert_blocks(blocks: &[Value]) -> ConvertedBlocks {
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
                let id = b.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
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
                let id = b
                    .get("tool_use_id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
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
    if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let f = tc.get("function").cloned().unwrap_or(Value::Null);
            content.push(json!({
                "type": "tool_use",
                "id": tc.get("id").and_then(|i| i.as_str()).unwrap_or(""),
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
    let (p, c) = extract_usage(data);
    let msg_id = format!(
        "msg_{}",
        v.get("id")
            .and_then(|i| i.as_str())
            .unwrap_or("xhx")
            .trim_start_matches("chatcmpl-")
    );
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

/// OpenAI tool_calls.arguments（JSON 字符串）→ Anthropic input（对象）。
fn parse_arguments(args: Option<&Value>) -> Value {
    match args {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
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

struct AnthropicSse {
    inner: Pin<Box<dyn Stream<Item = Result<RawBytes, reqwest::Error>> + Send>>,
    pending: BytesMut,
    model: String,
    msg_id: String,
    started: bool,
    text_open: bool,
    text_index: i64,
    tool_blocks: Vec<i64>,
    next_index: i64,
    input_tokens: i64,
    output_tokens: i64,
    stop_reason: Option<String>,
    finished: bool,
    entry: Arc<Mutex<RequestLog>>,
    logs: Arc<crate::logbuf::LogBuffer>,
    started_at: Instant,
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
        text_open: false,
        text_index: 0,
        tool_blocks: Vec::new(),
        next_index: 0,
        input_tokens: 0,
        output_tokens: 0,
        stop_reason: None,
        finished: false,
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
                // 上游结束：补齐收尾事件并落日志。
                if !stt.pending.is_empty() {
                    let line = stt.pending.split();
                    let mut out = handle_sse_line(&mut stt, &line);
                    out.extend(closing_events(&stt));
                    stt.pending = BytesMut::new();
                    stt.finished = true;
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
            st.msg_id = format!(
                "msg_{}",
                v.get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("xhx")
                    .trim_start_matches("chatcmpl-")
            );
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
            if !st.text_open {
                st.text_open = true;
                let idx = st.next_index;
                st.next_index += 1;
                out.extend(sse_event(
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": { "type": "text", "text": "" },
                    }),
                ));
                st.text_index = idx;
            }
            out.extend(sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": st.text_index,
                    "delta": { "type": "text_delta", "text": s },
                }),
            ));
        }
    }

    // 工具调用增量
    if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let f = tc.get("function").cloned().unwrap_or(Value::Null);
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let id = tc
                .get("id")
                .and_then(|i| i.as_str())
                .unwrap_or("")
                .to_string();
            let args = f
                .get("arguments")
                .and_then(|a| a.as_str())
                .unwrap_or("")
                .to_string();
            let idx = st.next_index;
            st.next_index += 1;
            st.tool_blocks.push(idx);
            out.extend(sse_event(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": {},
                    },
                }),
            ));
            if !args.is_empty() {
                out.extend(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "input_json_delta", "partial_json": args },
                    }),
                ));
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
        out.extend(closing_events(st));
        st.finished = true;
    }
    out
}

/// 收尾事件：content_block_stop → message_delta → message_stop。
fn closing_events(st: &AnthropicSse) -> Vec<u8> {
    let mut out = Vec::new();
    if st.text_open {
        out.extend(sse_event(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": st.text_index }),
        ));
    }
    for idx in &st.tool_blocks {
        out.extend(sse_event(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": idx }),
        ));
    }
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
            snapshot.account,
            snapshot.status,
            snapshot.duration_ms,
            snapshot.prompt_tokens,
            snapshot.completion_tokens,
            snapshot.error
        ));
    }
}

/// RFC3339 时间戳（本地时区）。
fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
