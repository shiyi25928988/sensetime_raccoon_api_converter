use crate::app::AppState;
use crate::logbuf::RequestLog;
use crate::logx;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use futures_util::stream::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// usage 累加器（流式时在帧里抓 usage）。
#[derive(Default, Clone)]
struct Usage {
    prompt: i64,
    completion: i64,
    reasoning: i64,
}

/// POST /v1/chat/completions —— 转发到上游，支持流式与非流式。
pub async fn handle_chat(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, crate::server::ApiError> {
    crate::server::check_v1_auth(&st, &headers)?;

    let entry = Arc::new(Mutex::new(RequestLog {
        time: now_rfc3339(),
        method: "POST".into(),
        path: "/v1/chat/completions".into(),
        model: String::new(),
        client_model: String::new(),
        account: String::new(),
        status: 0,
        stream: false,
        duration_ms: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        reasoning_tokens: 0,
        error: String::new(),
    }));
    let started = std::time::Instant::now();
    let usage = Arc::new(Mutex::new(Usage::default()));

    let result = handle_chat_inner(&st, &headers, body, &entry, &usage, started).await;
    match result {
        Ok(resp) => {
            // 流式响应的日志在流结束时写入（见 forward_stream）。
            if !entry.lock().unwrap().stream {
                finalize_log(&st, &entry, started, None);
            }
            Ok(resp)
        }
        Err(e) => {
            finalize_log(&st, &entry, started, Some(e.to_string()));
            // 429：带 retry-after 头返回（与旧行为一致）。
            if e.status == StatusCode::TOO_MANY_REQUESTS {
                let mut resp = e.into_response();
                let retry = st.cfg.accounts.cooldown_seconds.to_string();
                if let Ok(v) = retry.parse() {
                    resp.headers_mut().insert("retry-after", v);
                }
                return Ok(resp);
            }
            Err(e)
        }
    }
}

/// 落一条请求日志。
pub fn finalize_log(
    st: &AppState,
    entry: &Arc<Mutex<RequestLog>>,
    started: std::time::Instant,
    error: Option<String>,
) {
    let snapshot = {
        let mut g = entry.lock().unwrap();
        g.duration_ms = started.elapsed().as_millis() as i64;
        if let Some(e) = error {
            g.error = e;
            if g.status == 0 {
                g.status = 502;
            }
        }
        g.clone()
    };
    st.logs.add(snapshot.clone());
    if st.cfg.log.access_log {
        logx::info(&format!(
            "[access] POST /v1/chat/completions model={} account={} status={} stream={} duration_ms={} prompt={} completion={} reasoning={} error={}",
            snapshot.client_model,
            crate::account::mask_id(&snapshot.account),
            snapshot.status,
            snapshot.stream,
            snapshot.duration_ms,
            snapshot.prompt_tokens,
            snapshot.completion_tokens,
            snapshot.reasoning_tokens,
            snapshot.error
        ));
    }
}

async fn handle_chat_inner(
    st: &AppState,
    headers: &HeaderMap,
    body: Bytes,
    entry: &Arc<Mutex<RequestLog>>,
    usage: &Arc<Mutex<Usage>>,
    started: std::time::Instant,
) -> Result<Response, crate::server::ApiError> {
    // 兼容 Windows 下用 Set-Content -Encoding UTF8 生成的 JSON（带 BOM）。
    let raw: &[u8] = &body;
    let raw = if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &raw[3..]
    } else {
        raw
    };
    let mut fields: Map<String, Value> = match serde_json::from_slice(raw) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            return Err(crate::server::ApiError::bad_request(
                "请求体必须是 JSON 对象",
                "invalid_json",
            ))
        }
        Err(e) => {
            return Err(crate::server::ApiError::bad_request(
                format!("请求体不是合法 JSON：{}", e),
                "invalid_json",
            ))
        }
    };

    // 模型解析：缺省回填默认模型，其余原样透传。
    let mut client_model = fields
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if client_model.is_empty() {
        client_model = st.cfg.models.default.clone();
    }
    let upstream_model = client_model.clone();

    // 模型校验：目录为空时跳过校验，原样透传。
    if st.cfg.models.validate == "catalog" {
        if st.catalog.count().await == 0 {
            logx::warn(&format!(
                "[chat] 警告：模型目录为空，跳过模型校验（model={}）",
                client_model
            ));
        } else if !st.catalog.has(&upstream_model).await {
            logx::warn(&format!(
                "[chat] 未知模型 {}，拒绝请求（可用模型见 /v1/models）",
                client_model
            ));
            {
                let mut g = entry.lock().unwrap();
                g.status = StatusCode::BAD_REQUEST.as_u16();
                g.error = format!("未知模型 {}，可用模型见 /v1/models", client_model);
                g.client_model = client_model.clone();
                g.model = upstream_model.clone();
            }
            return Err(crate::server::ApiError::bad_request(
                format!("未知模型 {}，可用模型见 /v1/models", client_model),
                "model_not_found",
            ));
        }
    }

    let stream = fields
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    {
        let mut g = entry.lock().unwrap();
        g.model = upstream_model.clone();
        g.client_model = client_model.clone();
        g.stream = stream;
    }

    // 只替换 model 键，其余字段原样保留。
    fields.insert("model".into(), json!(upstream_model));
    let upstream_body = serde_json::to_vec(&Value::Object(fields)).map_err(|e| {
        crate::server::ApiError::internal(format!("序列化请求体失败：{}", e), "serialize_failed")
    })?;

    // session id：X-Session-Id 请求头优先，其次请求体的 user 字段。
    let session_id = crate::server::session_id(&headers, &upstream_body);
    let dispatched = dispatch(st, upstream_body, entry, &upstream_model, session_id.as_deref()).await?;
    let resp = dispatched.resp;
    entry.lock().unwrap().status = resp.status().as_u16();
    if stream {
        Ok(forward_stream(st, resp, entry, &client_model, usage, started).await)
    } else {
        Ok(forward_json(st, resp, entry, &client_model, usage).await)
    }
}

/// 选号 → 带重试转发上游；成功时交回上游响应与所用账号。
///
/// /v1/chat/completions（OpenAI 形状）与 /v1/messages（Anthropic 形状）共用这段
/// 「选号 / 重登 / 冷却 / 错误信封」逻辑，两种协议只在请求与响应的翻译层上不同。
///
/// 会话粘性：带 `session_id` 的请求恒用同一账号；401（重登后仍 401）、429 冷却、重登失败
/// 会解除该会话的绑定，下次请求重新分配；5xx 与网络错误只换号重试，不解绑。
pub struct Dispatched {
    pub resp: reqwest::Response,
    pub account: String,
}

pub async fn dispatch(
    st: &AppState,
    upstream_body: Vec<u8>,
    entry: &Arc<Mutex<RequestLog>>,
    upstream_model: &str,
    session_id: Option<&str>,
) -> Result<Dispatched, crate::server::ApiError> {
    let max_attempts = st.pool.max_attempts();
    let mut tried: HashMap<String, bool> = HashMap::new();
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_err = crate::server::ApiError::bad_gateway("上游请求失败", "upstream_error");
    let mut attempted = false;

    for attempt in 0..max_attempts {
        let account = match st.pool.pick_for_session(session_id, &tried).await {
            Some(a) => a,
            None => break,
        };
        attempted = true;
        tried.insert(account.id.clone(), true);
        entry.lock().unwrap().account = account.id.clone();
        logx::debug(&format!(
            "[chat] 选到账号 {}（第 {} 次尝试，model={}）",
            crate::account::mask_id(&account.id),
            attempt + 1,
            upstream_model
        ));

        let token = match st.pool.token(&account.id, false).await {
            Ok(t) => t,
            Err(e) => {
                logx::warn(&format!("[chat] 账号 {} 重登失败：{}", crate::account::mask_id(&account.id), e));
                unbind(st, session_id).await;
                last_err = crate::server::ApiError::bad_gateway(
                    format!("账号 {} 重登失败：{}", crate::account::mask_id(&account.id), e),
                    "token_refresh_failed",
                );
                last_status = StatusCode::BAD_GATEWAY;
                continue;
            }
        };

        let resp = match st.upstream.chat(&token, upstream_body.clone()).await {
            Ok(r) => r,
            Err(e) => {
                last_err = crate::server::ApiError::bad_gateway(
                    format!("转发上游失败：{}", e),
                    "upstream_network",
                );
                last_status = StatusCode::BAD_GATEWAY;
                continue;
            }
        };

        // 401 → 强制重登同账号并重试一次（不计入 max_attempts）。
        let resp = if resp.status() == StatusCode::UNAUTHORIZED {
            match st.pool.token(&account.id, true).await {
                Ok(t2) => match st.upstream.chat(&t2, upstream_body.clone()).await {
                    Ok(r2) => r2,
                    Err(e) => {
                        last_err = crate::server::ApiError::bad_gateway(
                            format!("转发上游失败：{}", e),
                            "upstream_network",
                        );
                        last_status = StatusCode::BAD_GATEWAY;
                        continue;
                    }
                },
                Err(e) => {
                    unbind(st, session_id).await;
                    logx::warn(&format!(
                        "[chat] 账号 {} 强制重登失败：{}",
                        crate::account::mask_id(&account.id),
                        e
                    ));
                    last_err = crate::server::ApiError::bad_gateway(
                        format!("账号 {} 强制重登失败：{}", crate::account::mask_id(&account.id), e),
                        "token_refresh_failed",
                    );
                    last_status = StatusCode::BAD_GATEWAY;
                    continue;
                }
            }
        } else {
            resp
        };

        let status = resp.status();
        if status.is_success() {
            entry.lock().unwrap().status = status.as_u16();
            return Ok(Dispatched {
                resp,
                account: account.id.clone(),
            });
        }
        let err_body = read_error_body(resp).await;
        match status {
            StatusCode::UNAUTHORIZED => {
                st.pool.mark_error(&account.id, "上游返回 401").await;
                unbind(st, session_id).await;
                last_err = build_upstream_error(status, &err_body);
                last_status = StatusCode::BAD_GATEWAY;
                continue;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                st.pool.cooldown(&account.id).await;
                unbind(st, session_id).await;
                logx::warn(&format!(
                    "[chat] 账号 {} 收到 429，进入冷却 {}",
                    crate::account::mask_id(&account.id),
                    st.cfg.accounts.cooldown_seconds
                ));
                last_err = build_upstream_error(status, &err_body);
                last_status = StatusCode::TOO_MANY_REQUESTS;
                continue;
            }
            s if s.as_u16() >= 500 => {
                last_err = build_upstream_error(status, &err_body);
                last_status = StatusCode::BAD_GATEWAY;
                continue;
            }
            // 其它 4xx：不换号，原样透传状态码与上游 message。
            _ => {
                let up = build_upstream_error(status, &err_body);
                {
                    let mut g = entry.lock().unwrap();
                    g.status = status.as_u16();
                    g.error = up.message.clone();
                }
                return Err(crate::server::ApiError::new(
                    status,
                    up.message,
                    &up.kind,
                    &up.code,
                ));
            }
        }
    }

    if !attempted {
        {
            let mut g = entry.lock().unwrap();
            g.status = StatusCode::SERVICE_UNAVAILABLE.as_u16();
            g.error = "no_account".into();
        }
        return Err(crate::server::ApiError::unavailable(
            "没有可用账号：请在管理面板导入认证 JSON 配置",
            "no_account",
        ));
    }

    if last_status == StatusCode::TOO_MANY_REQUESTS {
        {
            let mut g = entry.lock().unwrap();
            g.status = StatusCode::TOO_MANY_REQUESTS.as_u16();
            g.error = last_err.message.clone();
        }
        // 交给调用方按各自协议渲染错误信封（并补 retry-after）。
        return Err(crate::server::ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            last_err.message,
            &last_err.kind,
            &last_err.code,
        ));
    }
    {
        let mut g = entry.lock().unwrap();
        g.status = StatusCode::BAD_GATEWAY.as_u16();
        g.error = last_err.message.clone();
    }
    Err(crate::server::ApiError::new(
        StatusCode::BAD_GATEWAY,
        last_err.message,
        &last_err.kind,
        &last_err.code,
    ))
}

/// 解除会话绑定（无会话 id 时什么也不做）：下次请求重新分配账号。
async fn unbind(st: &AppState, session_id: Option<&str>) {
    if let Some(sid) = session_id {
        st.pool.sessions().unbind(sid);
    }
}

/// 把上游错误体转成错误信封。
fn build_upstream_error(status: StatusCode, body: &[u8]) -> crate::server::ApiError {
    let mut message = format!("上游返回 {}", status.as_u16());
    let mut code = format!("upstream_{}", status.as_u16());
    let mut kind = "upstream_error";
    if status == StatusCode::TOO_MANY_REQUESTS {
        kind = "rate_limit_error";
    }
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        let detail = v
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| v.get("details").and_then(|m| m.as_str()))
            .unwrap_or("");
        if !detail.is_empty() {
            message.push_str("：");
            message.push_str(detail);
        }
        if let Some(c) = v.get("code").and_then(|c| c.as_i64()) {
            code = format!("upstream_code_{}", c);
        }
    }
    crate::server::ApiError::new(status, message, kind, &code)
}

async fn read_error_body(resp: reqwest::Response) -> Vec<u8> {
    match resp.bytes().await {
        Ok(b) => {
            let v = b.to_vec();
            if v.len() > 64 * 1024 {
                v[..64 * 1024].to_vec()
            } else {
                v
            }
        }
        Err(_) => Vec::new(),
    }
}

/// 非流式：改写 model 后原样下发。
async fn forward_json(
    _st: &AppState,
    resp: reqwest::Response,
    entry: &Arc<Mutex<RequestLog>>,
    client_model: &str,
    usage: &Arc<Mutex<Usage>>,
) -> Response {
    let status = resp.status();
    let data = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            {
                let mut g = entry.lock().unwrap();
                g.status = StatusCode::BAD_GATEWAY.as_u16();
                g.error = format!("读取上游响应失败：{}", e);
            }
            return crate::server::ApiError::bad_gateway(
                format!("读取上游响应失败：{}", e),
                "upstream_read_error",
            )
            .into_response();
        }
    };
    apply_usage(usage, &data);
    {
        let u = usage.lock().unwrap();
        let mut g = entry.lock().unwrap();
        g.prompt_tokens = u.prompt;
        g.completion_tokens = u.completion;
        g.reasoning_tokens = u.reasoning;
        g.status = status.as_u16();
    }
    let rewritten = match serde_json::from_slice::<Value>(&data) {
        Ok(mut v) => {
            if let Some(o) = v.as_object_mut() {
                o.insert("model".into(), json!(client_model));
            }
            serde_json::to_vec(&v).unwrap_or(data.clone())
        }
        Err(_) => data.clone(),
    };
    let (model, account) = {
        let g = entry.lock().unwrap();
        (g.model.clone(), g.account.clone())
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header("x-xhx-model", model)
        .header("x-xhx-account", account)
        .body(Body::from(rewritten))
        .unwrap()
}

/// SSE 改写器的状态。
struct SseState {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    pending: BytesMut,
    model: String,
    usage: Arc<Mutex<Usage>>,
    logs: Arc<crate::logbuf::LogBuffer>,
    entry: Arc<Mutex<RequestLog>>,
    started: std::time::Instant,
    done: bool,
}

/// 流式：逐行透传 SSE，并把每帧的 model 改写为客户端请求名。
async fn forward_stream(
    st: &AppState,
    resp: reqwest::Response,
    entry: &Arc<Mutex<RequestLog>>,
    client_model: &str,
    usage: &Arc<Mutex<Usage>>,
    started: std::time::Instant,
) -> Response {
    let status = resp.status();
    let account = entry.lock().unwrap().account.clone();
    let model = entry.lock().unwrap().model.clone();
    let state = SseState {
        inner: Box::pin(resp.bytes_stream()),
        pending: BytesMut::new(),
        model: client_model.to_string(),
        usage: usage.clone(),
        logs: st.logs.clone(),
        entry: entry.clone(),
        started,
        done: false,
    };
    let stream = futures_util::stream::unfold(state, |mut st| async move {
        loop {
            // 优先吐出完整的一行。
            if let Some(pos) = st.pending.iter().position(|b| *b == b'\n') {
                let line = st.pending.split_to(pos + 1);
                let out = rewrite_sse_line(&line, &st.model, &st.usage);
                return Some((Ok::<Bytes, std::io::Error>(out), st));
            }
            if st.done {
                // 上游结束：冲掉剩余内容并落日志。
                if !st.pending.is_empty() {
                    let line = st.pending.split();
                    let out = rewrite_sse_line(&line, &st.model, &st.usage);
                    st.pending = BytesMut::new();
                    return Some((Ok(out), st));
                }
                let u = st.usage.lock().unwrap();
                let (p, c, r) = (u.prompt, u.completion, u.reasoning);
                drop(u);
                {
                    let mut g = st.entry.lock().unwrap();
                    g.prompt_tokens = p;
                    g.completion_tokens = c;
                    g.reasoning_tokens = r;
                }
                let snapshot = {
                    let mut g = st.entry.lock().unwrap();
                    g.duration_ms = st.started.elapsed().as_millis() as i64;
                    g.clone()
                };
                st.logs.add(snapshot.clone());
                if st.logs.access_enabled() {
                    logx::info(&format!(
                        "[access] POST /v1/chat/completions model={} account={} status={} stream=true duration_ms={} prompt={} completion={} reasoning={} error={}",
                        snapshot.client_model, crate::account::mask_id(&snapshot.account), snapshot.status, snapshot.duration_ms,
                        snapshot.prompt_tokens, snapshot.completion_tokens, snapshot.reasoning_tokens, snapshot.error
                    ));
                }
                return None;
            }
            match st.inner.next().await {
                Some(Ok(chunk)) => {
                    st.pending.extend_from_slice(&chunk);
                }
                Some(Err(e)) => {
                    logx::warn(&format!("[chat] 上游流中断：{}", e));
                    st.done = true;
                    {
                        let mut g = st.entry.lock().unwrap();
                        g.error = format!("上游流中断：{}", e);
                    }
                }
                None => st.done = true,
            }
        }
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .header("x-xhx-model", model)
        .header("x-xhx-account", account)
        .body(Body::from_stream(stream))
        .unwrap()
}

/// 改写一行 SSE（model 换成客户端请求名，并抓 usage）。
fn rewrite_sse_line(line: &[u8], model: &str, usage: &Arc<Mutex<Usage>>) -> Bytes {
    let text = String::from_utf8_lossy(line);
    let trimmed = text.trim_end_matches(['\r', '\n']);
    let ends_with_newline = text.ends_with('\n');
    if !trimmed.starts_with("data:") {
        return Bytes::copy_from_slice(line);
    }
    let payload = trimmed.trim_start_matches("data:").trim();
    if payload.is_empty() || payload == "[DONE]" {
        return Bytes::copy_from_slice(line);
    }
    match serde_json::from_str::<Value>(payload) {
        Ok(mut v) => {
            apply_usage(usage, payload.as_bytes());
            if let Some(o) = v.as_object_mut() {
                o.insert("model".into(), json!(model));
            }
            match serde_json::to_string(&v) {
                Ok(s) => {
                    let mut out = String::from("data: ");
                    out.push_str(&s);
                    if ends_with_newline {
                        out.push('\n');
                    }
                    Bytes::from(out)
                }
                Err(_) => Bytes::copy_from_slice(line),
            }
        }
        Err(_) => Bytes::copy_from_slice(line),
    }
}

/// 从一段 JSON 里抓 usage。
fn apply_usage(usage: &Arc<Mutex<Usage>>, raw: &[u8]) {
    let v: Value = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(_) => return,
    };
    let u = match v.get("usage") {
        Some(u) => u,
        None => return,
    };
    let prompt = u.get("prompt_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let completion = u.get("completion_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
    let reasoning = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let mut g = usage.lock().unwrap();
    if prompt > 0 {
        g.prompt = prompt;
    }
    if completion > 0 {
        g.completion = completion;
    }
    if reasoning > 0 {
        g.reasoning = reasoning;
    }
}

/// RFC3339 时间戳（本地时区）。
fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
