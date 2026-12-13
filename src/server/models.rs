use crate::app::AppState;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};

/// GET /v1/models —— OpenAI 形状的模型列表。
pub async fn handle_models(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_v1_auth(&st, &headers)?;
    let token = st.pool.active_token().await;
    if token.is_empty() {
        return Ok(Json(json!({ "object": "list", "data": [] })));
    }
    st.catalog.maybe_refresh(&token).await;
    let models = st.catalog.models().await;
    let created = st.started_at_ms / 1000;
    let mut data = Vec::new();
    for m in &models {
        let mut entry = json!({
            "id": m.id,
            // 部分第三方客户端只认 name；这里给和 id 一样的值，
            // 避免它们把 display_name（模型名）当成请求用的模型 ID 发出去。
            "name": m.id,
            "object": "model",
            "created": created,
            "owned_by": "xiaohuanxiong",
            "display_name": m.display_name,
            "description": m.description,
        });
        let credits = credits_of(m.billing_effective_multiplier.or(m.billing_multiplier));
        if !credits.is_empty() {
            entry["credits"] = json!(credits);
        }
        if let Some(v) = m.max_input_tokens {
            entry["max_input_tokens"] = json!(v);
        }
        if let Some(v) = m.max_output_tokens {
            entry["max_output_tokens"] = json!(v);
        }
        data.push(entry);
    }
    Ok(Json(json!({ "object": "list", "data": data })))
}

/// 把倍率格式化成紧凑文本（整数不带小数点，其余最多两位并裁零）。
pub fn credits_of(value: Option<f64>) -> String {
    let v = match value {
        Some(v) => v,
        None => return String::new(),
    };
    let rounded = (v * 100.0 + 0.5).floor() / 100.0;
    if (rounded - rounded.round()).abs() < f64::EPSILON {
        format!("x{} credits", rounded.round() as i64)
    } else {
        let mut s = format!("{:.2}", rounded);
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
        format!("x{} credits", s)
    }
}

/// 管理端模型目录。
pub async fn admin_models(
    axum::extract::State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::server::ApiError> {
    crate::server::check_admin_auth(&st, &headers, q.get("key").map(|s| s.as_str()))?;
    let token = st.pool.active_token().await;
    if !token.is_empty() && st.catalog.count().await == 0 {
        st.catalog.maybe_refresh(&token).await;
    }
    let models = st.catalog.models().await;
    let mut entries = Vec::new();
    for m in &models {
        let mut e = json!({
            "id": m.id,
            "display_name": m.display_name,
            "description": m.description,
            "tags": m.tags,
            "visible": m.visible,
        });
        let credits = credits_of(m.billing_effective_multiplier.or(m.billing_multiplier));
        if !credits.is_empty() {
            e["credits"] = json!(credits);
        }
        if let Some(v) = m.max_input_tokens {
            e["max_input_tokens"] = json!(v);
        }
        if let Some(v) = m.max_output_tokens {
            e["max_output_tokens"] = json!(v);
        }
        entries.push(e);
    }
    Ok(Json(json!({ "models": entries })))
}
