pub mod admin;
pub mod anthropic;
pub mod chat;
pub mod models;
pub mod panel;

use crate::app::AppState;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::Json;
use axum::Router;

/// 统一的错误信封（OpenAI 形状）。
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub kind: String,
    pub code: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>, kind: &str, code: &str) -> ApiError {
        ApiError {
            status,
            message: message.into(),
            kind: kind.to_string(),
            code: code.to_string(),
        }
    }
    pub fn bad_request(message: impl Into<String>, code: &str) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, message, "invalid_request_error", code)
    }
    pub fn not_found(message: impl Into<String>, code: &str) -> ApiError {
        ApiError::new(StatusCode::NOT_FOUND, message, "invalid_request_error", code)
    }
    pub fn internal(message: impl Into<String>, code: &str) -> ApiError {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, message, "upstream_error", code)
    }
    pub fn bad_gateway(message: impl Into<String>, code: &str) -> ApiError {
        ApiError::new(StatusCode::BAD_GATEWAY, message, "upstream_error", code)
    }
    pub fn unavailable(message: impl Into<String>, code: &str) -> ApiError {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message, "no_account_error", code)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}（code={}）", self.message, self.code)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "error": {
                "message": self.message,
                "type": self.kind,
                "code": self.code,
            }
        });
        (self.status, Json(body)).into_response()
    }
}

/// 组装路由表。
pub fn router(state: AppState) -> Router {
    let admin_enabled = state.cfg.admin.enabled;
    let max_body = state
        .cfg
        .max_body_mb
        .saturating_mul(1024 * 1024)
        .max(1024 * 1024) as usize;
    let mut r = Router::new()
        .route("/healthz", get(healthz))
        .route("/favicon.ico", get(favicon))
        .route("/v1/models", get(models::handle_models))
        .route("/v1/chat/completions", post(chat::handle_chat))
        .route("/v1/messages", post(anthropic::handle_messages))
        .route("/admin", get(panel::handle_panel))
        .route("/admin/", get(panel::handle_panel))
        .route("/admin/api/status", get(admin::admin_status))
        .route("/admin/api/accounts", get(admin::admin_accounts))
        .route("/admin/api/accounts/import", post(admin::admin_import))
        .route("/admin/api/accounts/import_json", post(admin::admin_import_json))
        .route("/admin/api/accounts/scan", post(admin::admin_scan))
        .route("/admin/api/accounts/balance", get(admin::admin_balance))
        .route(
            "/admin/api/accounts/:id",
            patch(admin::admin_update).delete(admin::admin_delete),
        )
        .route("/admin/api/accounts/:id/test", post(admin::admin_test))
        .route("/admin/api/models", get(models::admin_models))
        .route("/admin/api/requests", get(admin::admin_requests))
        .route("/admin/api/stats", get(admin::admin_stats))
        .route("/admin/api/usage/bills", get(admin::admin_bills))
        .route("/admin/api/apiconf", get(admin::admin_apiconf))
        .route("/admin/api/apikey", post(admin::admin_apikey))
        .route("/admin/api/checkin", get(admin::admin_checkin))
        .route("/admin/api/checkin/run", post(admin::admin_checkin_run));
    if !admin_enabled {
        r = r
            .route("/admin", get(|| async { StatusCode::NOT_FOUND }))
            .route("/admin/", get(|| async { StatusCode::NOT_FOUND }));
    }
    r.layer(axum::extract::DefaultBodyLimit::max(max_body))
        .with_state(state)
}

/// 取请求的 session id：先 `X-Session-Id` 请求头，再 OpenAI 请求体的 `user` 字段
/// （/v1/messages 没有 `user`，只认请求头）。都没有或非法返回 None（按无会话轮询）。
pub fn session_id(headers: &axum::http::HeaderMap, body: &[u8]) -> Option<String> {
    let from_header = crate::sessions::normalize(
        headers.get("x-session-id").and_then(|v| v.to_str().ok()),
    );
    if from_header.is_some() {
        return from_header;
    }
    let v = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    crate::sessions::normalize(v.get("user").and_then(|u| u.as_str()))
}

/// /v1 的 Bearer 鉴权（api_key 为空则不校验）。
pub fn check_v1_auth(st: &AppState, headers: &axum::http::HeaderMap) -> Result<(), ApiError> {
    // 运行时 key 可能在面板里被改过，所以不直接读 config。
    let key = st
        .api_key
        .read()
        .map(|k| k.clone())
        .unwrap_or_else(|e| e.into_inner().clone());
    if key.is_empty() {
        return Ok(());
    }
    // OpenAI 客户端用 Authorization: Bearer，Anthropic 客户端用 x-api-key，两种都收。
    let mut provided = bearer(headers);
    if provided.is_empty() {
        provided = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if !constant_time_eq(provided.as_bytes(), key.as_bytes()) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "API key 无效",
            "authentication_error",
            "invalid_api_key",
        ));
    }
    Ok(())
}

/// 管理鉴权：支持 Authorization: Bearer 与 ?key= 两种。
pub fn check_admin_auth(
    st: &AppState,
    headers: &axum::http::HeaderMap,
    query_key: Option<&str>,
) -> Result<(), ApiError> {
    let key = st.cfg.admin.api_key.as_str();
    if key.is_empty() {
        return Ok(());
    }
    let mut provided = bearer(headers);
    if provided.is_empty() {
        provided = query_key.unwrap_or("").to_string();
    }
    if !constant_time_eq(provided.as_bytes(), key.as_bytes()) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "管理密钥无效",
            "authentication_error",
            "invalid_admin_key",
        ));
    }
    Ok(())
}

pub fn bearer(headers: &axum::http::HeaderMap) -> String {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            let v = v.trim();
            match v.strip_prefix("Bearer ") {
                Some(rest) => rest.trim().to_string(),
                None => v.to_string(),
            }
        })
        .unwrap_or_default()
}

/// 常量时间比较，避免密钥比较的时序泄漏。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

async fn healthz(axum::extract::State(st): axum::extract::State<AppState>) -> Json<serde_json::Value> {
    let (total, _, available, _) = st.pool.counts().await;
    Json(serde_json::json!({
        "status": "ok",
        "version": st.version,
        "uptime_seconds": st.uptime_seconds(),
        "accounts": { "total": total, "available": available },
        "models": st.catalog.count().await,
    }))
}

async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}
