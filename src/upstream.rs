use anyhow::{anyhow, Result};
use reqwest::{header, Client, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

pub const MAX_CATALOG_BYTES: usize = 4 << 20;
pub const MAX_ERROR_BYTES: usize = 64 << 10;

/// 一条模型目录条目。
#[derive(Clone, Debug, serde::Serialize)]
pub struct Model {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub max_input_tokens: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub billing_multiplier: Option<f64>,
    pub billing_effective_multiplier: Option<f64>,
    pub visible: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Balance {
    pub available_points: Option<i64>,
    pub daily_points: Option<i64>,
    pub monthly_points: Option<i64>,
    pub reward_points: Option<i64>,
    pub topup_points: Option<i64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Bill {
    pub bill_id: String,
    pub client_type: String,
    pub event_name: String,
    pub biz_type: String,
    pub points: i64,
    pub created_at: String,
}

/// 密码重登失败的两类原因。
#[derive(Debug)]
pub enum LoginError {
    /// 凭据被拒（密码错、账号被封、401/403）：应记 last_error 并退避。
    Rejected(String),
    /// 暂时性故障（超时、网络、5xx、解析失败）：不改账号状态。
    Transient(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoginError::Rejected(m) => write!(f, "{}", m),
            LoginError::Transient(m) => write!(f, "{}", m),
        }
    }
}

/// 上游客户端（商汤小浣熊）。
#[derive(Clone)]
pub struct Upstream {
    pub client: Client,
    pub llm_base: String,
    pub auth_base: String,
    pub points_base: String,
    pub origin: String,
    pub extra_headers: BTreeMap<String, String>,
    /// 非流式请求的整体超时（0 = 不限制）；流式只受响应头超时约束
    pub request_timeout: Duration,
    pub header_timeout: Duration,
    pub login_timeout: Duration,
    pub catalog_timeout: Duration,
    pub balance_timeout: Duration,
    pub bills_timeout: Duration,
}

impl Upstream {
    pub fn build(
        connect_timeout: Duration,
        insecure_skip_verify: bool,
        user_agent: &str,
    ) -> Result<Client> {
        let mut b = Client::builder()
            .connect_timeout(connect_timeout)
            .pool_max_idle_per_host(10)
            .tcp_keepalive(Duration::from_secs(90))
            .danger_accept_invalid_certs(insecure_skip_verify);
        if !user_agent.is_empty() {
            b = b.user_agent(user_agent);
        }
        Ok(b.build()?)
    }

    fn base(&self, method: Method, url: String, token: Option<&str>) -> reqwest::RequestBuilder {
        let mut rb = self.client.request(method, url).header(header::ACCEPT, "application/json");
        for (k, v) in &self.extra_headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if let Some(t) = token {
            if !t.is_empty() {
                rb = rb.header(header::AUTHORIZATION, format!("Bearer {}", t));
            }
        }
        rb
    }

    /// 发一次 JSON 请求并读回响应体（受 limit 限制）。
    pub async fn do_json(
        &self,
        method: Method,
        url: String,
        body: Option<Vec<u8>>,
        token: Option<&str>,
        extra: &BTreeMap<&str, &str>,
        timeout: Duration,
        limit: usize,
    ) -> Result<(StatusCode, Vec<u8>)> {
        let mut rb = self.base(method, url, token);
        for (k, v) in extra {
            rb = rb.header(*k, *v);
        }
        if let Some(b) = body {
            rb = rb.header(header::CONTENT_TYPE, "application/json").body(b);
        }
        rb = rb.timeout(timeout);
        let resp = rb.send().await.map_err(|e| anyhow!("请求上游失败：{}", e))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| anyhow!("读取上游响应失败：{}", e))?;
        let mut data = bytes.to_vec();
        if data.len() > limit {
            data.truncate(limit);
        }
        Ok((status, data))
    }

    /// 转发聊天请求（返回原始响应，body 交给调用方流式处理）。
    pub async fn chat(&self, token: &str, body: Vec<u8>) -> Result<Response> {
        let url = format!("{}/chat/completions", self.llm_base);
        let streaming = is_streaming(&body);
        let mut rb = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "*/*")
            .header(header::AUTHORIZATION, format!("Bearer {}", token))
            .body(body);
        // 非流式才设整体超时：reqwest 的 timeout 会覆盖读正文，
        // 用在流式上会掐断长回复。
        if !streaming && !self.request_timeout.is_zero() {
            rb = rb.timeout(self.request_timeout);
        }
        // 只给「等响应头」设超时：拿到头之后不再限制流式正文。
        match tokio::time::timeout(self.header_timeout, rb.send()).await {
            Ok(res) => res.map_err(|e| anyhow!("转发上游失败：{}", e)),
            Err(_) => Err(anyhow!(
                "等待上游响应头超时（{}s）",
                self.header_timeout.as_secs()
            )),
        }
    }

    /// 拉取模型目录（GET {llm_base}/model_catalog）。
    pub async fn fetch_catalog(&self, token: &str) -> Result<Vec<Model>> {
        let url = format!("{}/model_catalog", self.llm_base);
        let (status, data) = self
            .do_json(
                Method::GET,
                url,
                None,
                Some(token),
                &BTreeMap::new(),
                self.catalog_timeout,
                MAX_CATALOG_BYTES,
            )
            .await?;
        if !status.is_success() {
            return Err(anyhow!(
                "拉取模型目录失败：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            ));
        }
        parse_catalog(&data)
    }

    /// 只读探测：返回上游状态码与解析出的模型条数（账号「测试」用）。
    pub async fn catalog_probe(&self, token: &str) -> Result<(u16, usize)> {
        let url = format!("{}/model_catalog", self.llm_base);
        let (status, data) = self
            .do_json(
                Method::GET,
                url,
                None,
                Some(token),
                &BTreeMap::new(),
                self.catalog_timeout,
                MAX_CATALOG_BYTES,
            )
            .await?;
        if !status.is_success() {
            return Err(anyhow!("HTTP {}: {}", status.as_u16(), json_message(&data)));
        }
        let models = parse_catalog(&data)?;
        Ok((status.as_u16(), models.len()))
    }

    /// 密码重登（POST {auth_base}/login_with_password）：手机号与密码字段 AES-128-CFB 加密。
    ///
    /// 成功返回 `(access_token, refresh_token)`。失败分两类：`Rejected`（凭据被拒，账号状态要记错并退避）
    /// 与 `Transient`（超时、网络、5xx、解析失败，不改账号状态）。
    pub async fn login_with_password(
        &self,
        phone: &str,
        password: &str,
    ) -> Result<(String, String), LoginError> {
        let url = format!("{}/login_with_password", self.auth_base);
        let body = serde_json::to_vec(&json!({
            "nation_code": "86",
            "phone": crate::crypto::encrypt_field(phone),
            "password": crate::crypto::encrypt_field(password),
        }))
        .map_err(|e| LoginError::Transient(format!("序列化登录请求失败：{}", e)))?;
        let login_referer = format!("{}/login", self.origin);
        let extra = BTreeMap::from([
            ("Origin", self.origin.as_str()),
            ("Referer", login_referer.as_str()),
        ]);
        let (status, data) = match self
            .do_json(
                Method::POST,
                url,
                Some(body),
                None,
                &extra,
                self.login_timeout,
                MAX_ERROR_BYTES,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return Err(LoginError::Transient(format!("登录请求失败：{}", e))),
        };
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(LoginError::Rejected(format!(
                "登录被拒：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            )));
        }
        if status.as_u16() >= 500 {
            return Err(LoginError::Transient(format!(
                "登录请求失败：HTTP {}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(LoginError::Rejected(format!(
                "登录被拒：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            )));
        }
        let v: Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(e) => return Err(LoginError::Transient(format!("解析登录响应失败：{}", e))),
        };
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(LoginError::Rejected(format!(
                "登录被拒：code={} message={}",
                code,
                v.get("message").and_then(|m| m.as_str()).unwrap_or("")
            )));
        }
        let access = v
            .get("data")
            .and_then(|d| d.get("access_token"))
            .and_then(|a| a.as_str())
            .unwrap_or("")
            .to_string();
        if access.is_empty() {
            return Err(LoginError::Rejected("登录被拒：上游未返回 access_token".into()));
        }
        let refresh = v
            .get("data")
            .and_then(|d| d.get("refresh_token"))
            .and_then(|a| a.as_str())
            .unwrap_or("")
            .to_string();
        Ok((access, refresh))
    }

    /// 查询积分余额（GET {points_base}/balance）。
    pub async fn balance(&self, token: &str) -> Result<Balance> {
        let url = format!("{}/balance", self.points_base);
        let (status, data) = self
            .do_json(
                Method::GET,
                url,
                None,
                Some(token),
                &BTreeMap::new(),
                self.balance_timeout,
                MAX_CATALOG_BYTES,
            )
            .await?;
        if !status.is_success() {
            return Err(anyhow!(
                "查询积分失败：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            ));
        }
        let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
            if code != 0 {
                return Err(anyhow!(
                    "查询积分失败：code={} message={}",
                    code,
                    v.get("message").and_then(|m| m.as_str()).unwrap_or("")
                ));
            }
        }
        let d = v.get("data").cloned().unwrap_or(Value::Null);
        let mut b = Balance::default();
        if let Some(m) = d.as_object() {
            b.available_points = flex_int(m.get("available_points"));
            b.daily_points = flex_int(m.get("daily_points"));
            b.monthly_points = flex_int(m.get("monthly_points"));
            b.reward_points = flex_int(m.get("reward_points"));
            b.topup_points = flex_int(m.get("topup_points"));
        }
        Ok(b)
    }

    /// 查询订阅权益（GET {auth_base}/entitlement_info）。
    pub async fn entitlement(&self, token: &str) -> Result<Value> {
        let url = format!("{}/entitlement_info", self.auth_base);
        let (status, data) = self
            .do_json(
                Method::GET,
                url,
                None,
                Some(token),
                &BTreeMap::new(),
                self.balance_timeout,
                MAX_CATALOG_BYTES,
            )
            .await?;
        if !status.is_success() {
            return Err(anyhow!(
                "查询订阅失败：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            ));
        }
        let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
            if code != 0 {
                return Err(anyhow!(
                    "查询订阅失败：code={} message={}",
                    code,
                    v.get("message").and_then(|m| m.as_str()).unwrap_or("")
                ));
            }
        }
        Ok(v.get("data").cloned().unwrap_or(Value::Null))
    }

    /// 查询积分账单（GET {origin}/api/web/points/v1/bills）。
    pub async fn bills(&self, token: &str, limit: u64) -> Result<Vec<Bill>> {
        let url = format!(
            "{}/api/web/points/v1/bills?paging.limit={}&paging.offset=0",
            self.origin, limit
        );
        let (status, data) = self
            .do_json(
                Method::GET,
                url,
                None,
                Some(token),
                &BTreeMap::new(),
                self.bills_timeout,
                MAX_CATALOG_BYTES,
            )
            .await?;
        if !status.is_success() {
            return Err(anyhow!(
                "查询积分账单失败：HTTP {}: {}",
                status.as_u16(),
                json_message(&data)
            ));
        }
        let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
            if code != 0 {
                return Err(anyhow!(
                    "查询积分账单失败：code={} message={}",
                    code,
                    v.get("message").and_then(|m| m.as_str()).unwrap_or("")
                ));
            }
        }
        let mut out = Vec::new();
        if let Some(items) = v
            .get("data")
            .and_then(|d| d.get("items"))
            .and_then(|i| i.as_array())
        {
            for it in items {
                out.push(Bill {
                    bill_id: it.get("bill_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    client_type: it.get("client_type").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    event_name: it.get("event_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    biz_type: it.get("biz_type").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    points: it.get("points").and_then(|v| v.as_i64()).unwrap_or(0),
                    created_at: it.get("created_at").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                });
            }
        }
        Ok(out)
    }
}

/// 判断请求体是否要求流式。
fn is_streaming(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("stream").and_then(|s| s.as_bool()))
        .unwrap_or(false)
}

fn flex_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 从上游错误体里取人类可读文案。
pub fn json_message(data: &[u8]) -> String {
    let v: Value = match serde_json::from_slice(data) {
        Ok(v) => v,
        Err(_) => {
            let text = String::from_utf8_lossy(data);
            let t = text.trim();
            return if t.chars().count() > 200 {
                t.chars().take(200).collect()
            } else {
                t.to_string()
            };
        }
    };
    for key in ["message", "msg"] {
        if let Some(s) = v.get(key).and_then(|m| m.as_str()) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    if let Some(s) = v
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    String::new()
}

/// 解析模型目录响应（平铺 categories[].models，同名首次出现者胜）。
pub fn parse_catalog(data: &[u8]) -> Result<Vec<Model>> {
    let probe: Value = serde_json::from_slice(data).map_err(|e| anyhow!("解析模型目录失败：{}", e))?;
    if let Some(code) = probe.get("code").and_then(|c| c.as_i64()) {
        if code != 0 {
            return Err(anyhow!(
                "模型目录返回异常 code={} message={}",
                code,
                probe.get("message").and_then(|m| m.as_str()).unwrap_or("")
            ));
        }
    }
    let root = match probe.get("data") {
        Some(Value::Null) | None => probe.clone(),
        Some(d) => d.clone(),
    };
    let mut models: Vec<Model> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(cats) = root.get("categories").and_then(|c| c.as_array()) {
        for cat in cats {
            let list = match cat.get("models").and_then(|m| m.as_array()) {
                Some(l) => l,
                None => continue,
            };
            for entry in list {
                let m = match normalize_catalog_entry(entry) {
                    Some(m) => m,
                    None => continue,
                };
                if seen.iter().any(|s| *s == m.id) {
                    continue;
                }
                seen.push(m.id.clone());
                models.push(m);
            }
        }
    }
    Ok(models)
}

fn normalize_catalog_entry(entry: &Value) -> Option<Model> {
    let name = entry
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry
                .get("model_name")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })?
        .to_string();
    // 上游的字段命名有点绕，这里要按实际含义取值：
    //   description        = 模型名称（如 Raccoon-Work、SenseNova-6.8-Flash-Lite）
    //   display_description = 一句话描述（如「适合复杂办公任务、代码开发、调试和图像识别等任务」）
    // 早前把两者取反了，导致 /v1/models 的 display_name 全是描述文字，
    // 第三方客户端（Cherry Studio / NextChat 等）列出来的就只有「说明」而没有模型名。
    let title = entry
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let display_desc = entry
        .get("display_description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut display_name = title;
    if display_name.is_empty() {
        display_name = name.clone();
    }
    let description = display_desc;
    let params = entry.get("params");
    let pick = |top: Option<&Value>, nested: Option<&Value>| -> Option<i64> {
        let v = top.or(nested)?;
        v.as_f64().map(|f| f as i64)
    };
    let tags = entry
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|t| t.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    Some(Model {
        id: name,
        display_name,
        description,
        tags,
        max_input_tokens: pick(
            entry.get("context_window"),
            params.and_then(|p| p.get("context_window")),
        ),
        max_output_tokens: pick(entry.get("max_tokens"), params.and_then(|p| p.get("max_tokens"))),
        billing_multiplier: entry.get("billing_multiplier").and_then(|v| v.as_f64()),
        billing_effective_multiplier: entry.get("billing_effective_multiplier").and_then(|v| v.as_f64()),
        visible: entry.get("visible").and_then(|v| v.as_bool()).unwrap_or(true),
    })
}
