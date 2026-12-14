use crate::account::Account;
use crate::app::AppState;
use crate::logx;
use axum::extract::{Multipart, Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;

/// GET /admin/api/status
pub async fn admin_status(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let (total, enabled, available, cooldown) = st.pool.counts().await;
    Ok(Json(json!({
        "version": st.version,
        "started_at": st.started_at,
        "uptime_seconds": st.uptime_seconds(),
        "listen": st.cfg.listen,
        "strategy": st.pool.strategy(),
        "selected": st.pool.selected().await,
        "accounts": { "total": total, "enabled": enabled, "available": available, "cooldown": cooldown },
        "models": {
            "count": st.catalog.count().await,
            "source": st.catalog.source().await,
            "refreshed_at": st.catalog.refreshed_at().await,
        },
        "checkin": { "enabled": st.cfg.checkin.enabled, "time": st.cfg.checkin.time },
    })))
}

/// GET /admin/api/accounts
pub async fn admin_accounts(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    Ok(Json(json!(st.pool.views().await)))
}

/// POST /admin/api/accounts/select —— 手动切换账号。
///
/// body: {"id": "acct-xxx"} 切到指定账号；{"id": null} 取消手动切换。
pub async fn admin_select(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| {
        crate::server::ApiError::bad_request(format!("请求体不是合法 JSON：{}", e), "invalid_json")
    })?;
    let id = match v.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        _ => {
            return Err(crate::server::ApiError::bad_request(
                "id 必须是字符串或 null",
                "invalid_id",
            ))
        }
    };
    if id.is_empty() {
        st.pool
            .clear_selection()
            .await
            .map_err(|e| crate::server::ApiError::internal(e.to_string(), "select_failed"))?;
    } else {
        st.pool.select(&id).await.map_err(|e| {
            crate::server::ApiError::not_found(e.to_string(), "account_not_found")
        })?;
    }
    Ok(Json(json!({
        "ok": true,
        "selected": st.pool.selected().await,
        "strategy": st.pool.strategy(),
    })))
}

/// POST /admin/api/accounts/{id}/activate —— 手动切换到指定账号（面板按钮用）。
pub async fn admin_activate(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    st.pool.select(&id).await.map_err(|e| {
        crate::server::ApiError::not_found(e.to_string(), "account_not_found")
    })?;
    Ok(Json(json!({ "ok": true, "selected": id })))
}

/// POST /admin/api/accounts/import —— 导入一个或多个认证 JSON 文件（multipart）。
pub async fn admin_import(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let mut files: Vec<(String, String)> = Vec::new();
    while let Some(field) = multipart.next_field().await.map_err(|e| {
        crate::server::ApiError::bad_request(format!("读取上传内容失败：{}", e), "invalid_multipart")
    })? {
        let name = field
            .file_name()
            .map(|s| s.to_string())
            .or_else(|| field.name().map(|s| s.to_string()))
            .unwrap_or_else(|| "upload.json".to_string());
        let data = field.bytes().await.map_err(|e| {
            crate::server::ApiError::bad_request(format!("读取上传内容失败：{}", e), "invalid_multipart")
        })?;
        let text = String::from_utf8_lossy(&data).to_string();
        files.push((name, text));
    }
    import_files(&st, files).await
}

/// POST /admin/api/accounts/import_json —— 直接粘贴 JSON 文本导入。
///
/// body: {"files": [{"name": "a.json", "content": "{...}"}]} 或 {"content": "{...}"}
pub async fn admin_import_json(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| {
        crate::server::ApiError::bad_request(format!("请求体不是合法 JSON：{}", e), "invalid_json")
    })?;
    let mut files: Vec<(String, String)> = Vec::new();
    if let Some(list) = v.get("files").and_then(|f| f.as_array()) {
        for item in list {
            let name = item
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("pasted.json")
                .to_string();
            let content = item
                .get("content")
                .and_then(|x| x.as_str())
                .or_else(|| item.get("json").and_then(|x| x.as_str()))
                .unwrap_or("")
                .to_string();
            files.push((name, content));
        }
    } else if let Some(content) = v.get("content").and_then(|x| x.as_str()) {
        files.push((
            v.get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("pasted.json")
                .to_string(),
            content.to_string(),
        ));
    }
    if files.is_empty() {
        return Err(crate::server::ApiError::bad_request(
            "请求体里没有可导入的内容（需要 content 或 files[]）",
            "empty_import",
        ));
    }
    import_files(&st, files).await
}

/// 导入逻辑：解析每个文件 → 合并进池 → 可选逐个验证 token。
async fn import_files(
    st: &AppState,
    files: Vec<(String, String)>,
) -> Result<Json<Value>, crate::server::ApiError> {
    let mut parsed: Vec<Account> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut imported_names: Vec<String> = Vec::new();
    for (name, content) in &files {
        match Account::parse_import(content, name) {
            Ok(accs) => {
                for a in accs {
                    parsed.push(a);
                }
                imported_names.push(name.clone());
            }
            Err(e) => {
                errors.push(json!({ "file": name, "error": e.to_string() }));
            }
        }
    }
    if parsed.is_empty() {
        let detail = errors
            .iter()
            .map(|e| e.get("error").and_then(|x| x.as_str()).unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(crate::server::ApiError::bad_request(
            format!("没有解析到任何账号：{}", detail),
            "invalid_credentials",
        ));
    }
    let (added, updated) = st
        .pool
        .import(parsed)
        .await
        .map_err(|e| crate::server::ApiError::internal(e.to_string(), "persist_failed"))?;
    logx::info(&format!(
        "[admin] 导入账号：新增 {} 个，更新 {} 个（文件 {} 个）",
        added,
        updated,
        imported_names.len()
    ));

    // 可选：导入后逐个验证 token（只读打上游模型目录）。
    let mut verified = Vec::new();
    if st.cfg.accounts.verify_on_import {
        for view in st.pool.views().await {
            if imported_names.iter().any(|n| *n == view.source) {
                match st.pool.test_token(&view.id).await {
                    Ok((status, models)) => verified.push(json!({
                        "id": view.id,
                        "name": view.name,
                        "ok": true,
                        "status": status,
                        "models": models,
                    })),
                    Err(e) => verified.push(json!({
                        "id": view.id,
                        "name": view.name,
                        "ok": false,
                        "error": e.to_string(),
                    })),
                }
            }
        }
    }
    Ok(Json(json!({
        "ok": true,
        "added": added,
        "updated": updated,
        "files": imported_names,
        "errors": errors,
        "verified": verified,
        "accounts": st.pool.views().await,
    })))
}

/// POST /admin/api/accounts/scan —— 重新扫描 accounts.dir 目录里的 *.json。
pub async fn admin_scan(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let n = st
        .pool
        .scan_dir()
        .await
        .map_err(|e| crate::server::ApiError::internal(e.to_string(), "scan_failed"))?;
    Ok(Json(json!({ "ok": true, "imported": n, "accounts": st.pool.views().await })))
}

/// PATCH /admin/api/accounts/{id}
pub async fn admin_update(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| {
        crate::server::ApiError::bad_request(format!("请求体不是合法 JSON：{}", e), "invalid_json")
    })?;
    st.pool
        .update(&id, v)
        .await
        .map_err(|e| crate::server::ApiError::not_found(e.to_string(), "account_not_found"))?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

/// DELETE /admin/api/accounts/{id}
pub async fn admin_delete(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    st.pool
        .remove(&id)
        .await
        .map_err(|e| crate::server::ApiError::not_found(e.to_string(), "account_not_found"))?;
    Ok(Json(json!({ "ok": true, "deleted": id })))
}

/// POST /admin/api/accounts/{id}/test —— 用该账号 token 只读打一次上游目录。
pub async fn admin_test(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    match st.pool.test_token(&id).await {
        Ok((status, models)) => Ok(Json(json!({ "ok": true, "status": status, "models": models }))),
        Err(e) => Ok(Json(json!({ "ok": false, "status": 0, "error": e.to_string() }))),
    }
}

/// GET /admin/api/accounts/balance —— 每个账号的积分与订阅。
pub async fn admin_balance(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    // 实时拉上游余额，并回写账号池：面板上显示的积分随之更新。
    let mut result = st.pool.refresh_points().await;
    for entry in result.iter_mut() {
        let id = entry
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        let token = st.pool.token_for(&id).await;
        if token.is_empty() {
            continue;
        }
        if let Ok(ent) = st.upstream.entitlement(&token).await {
            let mut sub = serde_json::Map::new();
            if let Some(office) = ent.get("office") {
                if let Some(p) = office.get("pro_enable") {
                    sub.insert("office_pro_enable".into(), p.clone());
                }
                if let Some(p) = office.get("active_plan").and_then(|p| p.get("type")) {
                    sub.insert("office_active_plan_type".into(), p.clone());
                }
            }
            entry["subscription"] = Value::Object(sub);
        }
    }
    Ok(Json(Value::Array(result)))
}

/// 一个维度的用量累加器。
#[derive(Default, Clone)]
struct UsageAgg {
    requests: i64,
    errors: i64,
    stream: i64,
    prompt_tokens: i64,
    completion_tokens: i64,
    reasoning_tokens: i64,
    duration_sum: i64,
    duration_count: i64,
}

impl UsageAgg {
    fn push(&mut self, r: &crate::logbuf::RequestLog) {
        self.requests += 1;
        if r.status >= 400 || !r.error.is_empty() {
            self.errors += 1;
        }
        if r.stream {
            self.stream += 1;
        }
        self.prompt_tokens += r.prompt_tokens;
        self.completion_tokens += r.completion_tokens;
        self.reasoning_tokens += r.reasoning_tokens;
        if r.duration_ms > 0 {
            self.duration_sum += r.duration_ms;
            self.duration_count += 1;
        }
    }

    fn avg_duration(&self) -> i64 {
        if self.duration_count == 0 {
            0
        } else {
            self.duration_sum / self.duration_count
        }
    }

    fn total_tokens(&self) -> i64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// GET /admin/api/stats —— 用量统计（基于进程内请求日志缓冲）。
///
/// 统计窗口 = 进程内最近 N 条请求（config log.buffer_size，默认 500），重启后重新计数。
pub async fn admin_stats(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let logs = st.logs.snapshot();

    let mut totals = UsageAgg::default();
    let mut by_model: HashMap<String, UsageAgg> = HashMap::new();
    let mut by_account: HashMap<String, UsageAgg> = HashMap::new();
    let mut by_hour: HashMap<String, UsageAgg> = HashMap::new();
    for r in &logs {
        totals.push(r);
        let model = if r.client_model.is_empty() {
            r.model.clone()
        } else {
            r.client_model.clone()
        };
        by_model.entry(model).or_default().push(r);
        let account = if r.account.is_empty() {
            "(未知)".to_string()
        } else {
            r.account.clone()
        };
        by_account.entry(account).or_default().push(r);
        // time 形如 2026-12-14T21:15:26.123+08:00，截到小时
        if r.time.len() >= 13 {
            by_hour.entry(r.time[..13].to_string()).or_default().push(r);
        }
    }

    // 模型目录：补上显示名与计费倍率
    let mut meta: HashMap<String, (String, String)> = HashMap::new();
    for m in st.catalog.models().await {
        let credits = crate::server::models::credits_of(
            m.billing_effective_multiplier.or(m.billing_multiplier),
        );
        meta.insert(m.id.clone(), (m.display_name.clone(), credits));
    }

    let mut models_out: Vec<Value> = by_model
        .into_iter()
        .map(|(model, a)| {
            let (display, credits) = meta.get(&model).cloned().unwrap_or_default();
            json!({
                "model": model,
                "display_name": display,
                "credits": credits,
                "requests": a.requests,
                "errors": a.errors,
                "stream": a.stream,
                "prompt_tokens": a.prompt_tokens,
                "completion_tokens": a.completion_tokens,
                "reasoning_tokens": a.reasoning_tokens,
                "total_tokens": a.total_tokens(),
                "avg_duration_ms": a.avg_duration(),
            })
        })
        .collect();
    models_out.sort_by(|a, b| {
        let av = a.get("total_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let bv = b.get("total_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        bv.cmp(&av)
    });

    let mut accounts_out: Vec<Value> = by_account
        .into_iter()
        .map(|(account, a)| {
            json!({
                "account": account,
                "requests": a.requests,
                "errors": a.errors,
                "stream": a.stream,
                "prompt_tokens": a.prompt_tokens,
                "completion_tokens": a.completion_tokens,
                "reasoning_tokens": a.reasoning_tokens,
                "total_tokens": a.total_tokens(),
                "avg_duration_ms": a.avg_duration(),
            })
        })
        .collect();
    accounts_out.sort_by(|a, b| {
        let av = a.get("requests").and_then(|v| v.as_i64()).unwrap_or(0);
        let bv = b.get("requests").and_then(|v| v.as_i64()).unwrap_or(0);
        bv.cmp(&av)
    });

    // 补齐最近 24 小时（没有请求的小时也要占位，图表才连续）
    let mut hours_out: Vec<Value> = Vec::new();
    let now = chrono::Local::now();
    for i in 0..24 {
        let key = (now - chrono::Duration::hours(23 - i))
            .format("%Y-%m-%dT%H")
            .to_string();
        let a = by_hour.remove(&key).unwrap_or_default();
        hours_out.push(json!({
            "hour": key,
            "requests": a.requests,
            "errors": a.errors,
            "prompt_tokens": a.prompt_tokens,
            "completion_tokens": a.completion_tokens,
            "total_tokens": a.total_tokens(),
        }));
    }

    Ok(Json(json!({
        "window": {
            "requests": logs.len(),
            "capacity": st.logs.capacity(),
            "started_at": st.started_at,
        },
        "totals": {
            "requests": totals.requests,
            "errors": totals.errors,
            "stream": totals.stream,
            "non_stream": totals.requests - totals.stream,
            "prompt_tokens": totals.prompt_tokens,
            "completion_tokens": totals.completion_tokens,
            "reasoning_tokens": totals.reasoning_tokens,
            "total_tokens": totals.total_tokens(),
            "avg_duration_ms": totals.avg_duration(),
        },
        "by_model": models_out,
        "by_account": accounts_out,
        "by_hour": hours_out,
    })))
}

/// GET /admin/api/usage/bills —— 各账号最近的上游积分账单（真实扣费记录）。
///
/// 每个账号并发查一次上游账单接口；limit 默认取 config checkin.bills_limit。
pub async fn admin_bills(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<u64>().ok())
        .unwrap_or(st.cfg.checkin.bills_limit)
        .min(100);

    let views = st.pool.views().await;
    let mut tasks = Vec::new();
    for v in views {
        let up = st.upstream.clone();
        let pool = st.pool.clone();
        let id = v.id.clone();
        let name = v.name.clone();
        tasks.push(tokio::spawn(async move {
            let mut entry = json!({ "id": id, "name": name, "bills": [], "points_total": 0 });
            let token = pool.token_for(&id).await;
            if token.is_empty() {
                entry["error"] = json!("账号没有可用 token");
                return entry;
            }
            match up.bills(&token, limit).await {
                Ok(bills) => {
                    let mut total = 0i64;
                    let mut list = Vec::new();
                    for b in &bills {
                        total += b.points;
                        list.push(json!({
                            "time": b.created_at,
                            "event_name": b.event_name,
                            "biz_type": b.biz_type,
                            "client_type": b.client_type,
                            "points": b.points,
                        }));
                    }
                    entry["points_total"] = json!(total);
                    entry["bills"] = Value::Array(list);
                }
                Err(e) => {
                    entry["error"] = json!(e.to_string());
                }
            }
            entry
        }));
    }

    let mut result = Vec::new();
    for t in tasks {
        match t.await {
            Ok(v) => result.push(v),
            Err(e) => result.push(json!({ "error": e.to_string() })),
        }
    }
    Ok(Json(Value::Array(result)))
}

/// GET /admin/api/requests?limit=N
pub async fn admin_requests(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(100)
        .min(st.cfg.log.buffer_size.max(1));
    Ok(Json(Value::Array(st.logs.last(limit))))
}

/// GET /admin/api/checkin
pub async fn admin_checkin(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    Ok(Json(Value::Array(st.checkin.views().await)))
}

/// POST /admin/api/checkin/run —— 立即跑一次签到。
pub async fn admin_checkin_run(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Response, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let st2 = st.clone();
    tokio::spawn(async move {
        st2.checkin.check_all().await;
    });
    Ok(Json(json!({ "ok": true, "message": "签到任务已触发" })).into_response())
}

/// GET /admin/api/apiconf —— 面板「API 配置」页签：对外暴露的接入信息。
pub async fn admin_apiconf(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let (host, port) = split_listen(&st.cfg.listen);
    let root = format!("http://{}:{}", host, port);
    let key = st
        .api_key
        .read()
        .map(|k| k.clone())
        .unwrap_or_else(|e| e.into_inner().clone());
    let admin_key = st.cfg.admin.api_key.clone();
    let panel_url = if admin_key.is_empty() {
        format!("{}/admin", root)
    } else {
        format!("{}/admin?key={}", root, admin_key)
    };
    // 目录为空时用当前账号的 token 补拉一次，面板才有模型可复制。
    let token = st.pool.active_token().await;
    if !token.is_empty() && st.catalog.count().await == 0 {
        st.catalog.maybe_refresh(&token).await;
    }
    let models: Vec<Value> = st
        .catalog
        .models()
        .await
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "display_name": m.display_name,
                "description": m.description,
                "credits": crate::server::models::credits_of(
                    m.billing_effective_multiplier.or(m.billing_multiplier)
                ),
            })
        })
        .collect();
    Ok(Json(json!({
        "version": st.version,
        "listen": st.cfg.listen,
        "host": host,
        "port": port,
        "root_url": root,
        "base_url": format!("{}/v1", root),
        "messages_url": format!("{}/v1/messages", root),
        "panel_url": panel_url,
        "api_key": key,
        "api_key_enabled": !key.is_empty(),
        "admin_key": admin_key,
        "admin_key_enabled": !st.cfg.admin.api_key.is_empty(),
        "default_model": st.cfg.models.default,
        "models": models,
        "endpoints": [
            { "method": "POST", "path": "/v1/chat/completions", "desc": "OpenAI 兼容对话（支持 stream）" },
            { "method": "POST", "path": "/v1/messages", "desc": "Anthropic Messages 兼容（支持 stream）" },
            { "method": "GET", "path": "/v1/models", "desc": "模型列表" },
            { "method": "GET", "path": "/healthz", "desc": "健康检查" },
            { "method": "GET", "path": "/admin", "desc": "管理面板" },
            { "method": "GET", "path": "/admin/api/apiconf", "desc": "本页展示的 API 配置" },
        ],
    })))
}

/// POST /admin/api/apikey —— 生成 / 设置 / 关闭运行时 API Key。
///
/// body: {"action":"generate"} 生成新的 key；{"action":"set","key":"xxx"} 自定义；
///       {"action":"disable"} 关闭鉴权（任何人都能直接调用）。
pub async fn admin_apikey(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let v: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let action = v
        .get("action")
        .and_then(|x| x.as_str())
        .unwrap_or("generate")
        .to_string();
    let new_key = match action.as_str() {
        "generate" => random_key(),
        "set" => v
            .get("key")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        "disable" => String::new(),
        other => {
            return Err(crate::server::ApiError::bad_request(
                format!("不支持的操作：{}", other),
                "invalid_action",
            ))
        }
    };
    {
        let mut guard = st
            .api_key
            .write()
            .map_err(|_| crate::server::ApiError::internal("运行时状态锁异常", "lock_poisoned"))?;
        *guard = new_key.clone();
    }
    let enabled = !new_key.is_empty();
    // 回写配置文件，重启后仍然生效（注释与其它字段原样保留）。
    let persisted = match patch_config_api_key(&st.config_path, &new_key) {
        Ok(()) => true,
        Err(e) => {
            logx::warn(&format!("[admin] 回写 {} 失败：{}", st.config_path, e));
            false
        }
    };
    logx::info(&format!(
        "[admin] API Key 已更新：动作={} 启用={} 回写配置={}",
        action, enabled, persisted
    ));
    Ok(Json(json!({
        "ok": true,
        "api_key": new_key,
        "api_key_enabled": enabled,
        "persisted": persisted,
    })))
}

/// 拆分监听地址，通配主机名归一为 127.0.0.1。
fn split_listen(listen: &str) -> (String, String) {
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) => (
            h.trim().trim_start_matches('[').trim_end_matches(']').to_string(),
            p.trim().to_string(),
        ),
        None => ("127.0.0.1".to_string(), "3066".to_string()),
    };
    let host = if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "127.0.0.1".to_string()
    } else {
        host
    };
    (host, port)
}

/// 生成 32 位十六进制随机串（用作客户端 API Key）。
fn random_key() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ ((std::process::id() as u64) << 32);
    let mut out = String::new();
    for _ in 0..2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(seed);
        seed = h.finish();
        out.push_str(&format!("{:016x}", seed));
    }
    out
}

/// 把配置文件里的顶层 api_key 改成指定值（其余内容原样保留）。
fn patch_config_api_key(path: &str, key: &str) -> Result<(), String> {
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let marker = "\"api_key\"";
    let pos = raw.find(marker).ok_or("配置里找不到 api_key 字段")?;
    let after_marker = pos + marker.len();
    let colon = raw[after_marker..]
        .find(':')
        .map(|i| after_marker + i)
        .ok_or("api_key 后面没有冒号")?;
    let rest = &raw[colon + 1..];
    let lead = rest.len() - rest.trim_start().len();
    let q1 = colon + 1 + lead;
    if !raw[q1..].starts_with('"') {
        return Err("api_key 的值不是字符串".to_string());
    }
    let q2 = raw[q1 + 1..]
        .find('"')
        .map(|i| q1 + 1 + i)
        .ok_or("api_key 的字符串没有闭合")?;
    let mut out = String::with_capacity(raw.len() + key.len());
    out.push_str(&raw[..q1 + 1]);
    out.push_str(key);
    out.push_str(&raw[q2..]);
    std::fs::write(path, out).map_err(|e| e.to_string())
}
