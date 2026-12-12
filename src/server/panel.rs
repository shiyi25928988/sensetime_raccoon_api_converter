use crate::app::AppState;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};

const PANEL_HTML: &str = include_str!("../panel.html");

/// GET /admin —— 内嵌管理面板（单文件、零外部依赖）。
pub async fn handle_panel(
    axum::extract::State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let title = if st.cfg.admin.title.is_empty() {
        "小浣熊反代".to_string()
    } else {
        st.cfg.admin.title.clone()
    };
    let html = PANEL_HTML.replace(
        "<title>小浣熊反代 · 管理面板</title>",
        &format!("<title>{} · 管理面板</title>", title),
    );
    Ok((
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response())
}
