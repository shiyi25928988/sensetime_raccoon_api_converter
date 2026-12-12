use crate::jwt;
use anyhow::{anyhow, Result};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// 账号记录（内部结构，落盘到 data/accounts.json）。
///
/// 导入用户提供的「认证配置 JSON」时，未知字段原样保留在 `extra` 里，回写时不会丢。
#[derive(Clone, Debug)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub phone: String,
    pub user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub enabled: bool,
    pub priority: i64,
    pub last_refresh_at: i64,
    pub cooldown_until: i64,
    pub last_error: String,
    pub points: Option<Value>,
    /// 导入来源文件名（手动导入时可辨认是哪个 JSON）
    pub source: String,
    pub extra: BTreeMap<String, Value>,
}

impl Account {
    pub fn new_empty() -> Account {
        Account {
            id: String::new(),
            name: String::new(),
            phone: String::new(),
            user_id: String::new(),
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at: 0,
            enabled: true,
            priority: 100,
            last_refresh_at: 0,
            cooldown_until: 0,
            last_error: String::new(),
            points: None,
            source: String::new(),
            extra: BTreeMap::new(),
        }
    }

    /// 转成落盘 JSON：保留未知字段。
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        if !self.phone.is_empty() {
            m.insert("phone".into(), Value::String(self.phone.clone()));
        }
        let mut auth = Map::new();
        auth.insert("access_token".into(), Value::String(self.access_token.clone()));
        if !self.refresh_token.is_empty() {
            auth.insert("refresh_token".into(), Value::String(self.refresh_token.clone()));
        }
        m.insert("authorization".into(), Value::Object(auth));
        if let Some(p) = &self.points {
            m.insert("points".into(), p.clone());
        }
        m.insert("id".into(), Value::String(self.id.clone()));
        m.insert("name".into(), Value::String(self.name.clone()));
        if !self.user_id.is_empty() {
            m.insert("user_id".into(), Value::String(self.user_id.clone()));
        }
        m.insert("expires_at".into(), Value::from(self.expires_at));
        m.insert("enabled".into(), Value::Bool(self.enabled));
        m.insert("priority".into(), Value::from(self.priority));
        m.insert("last_refresh_at".into(), Value::from(self.last_refresh_at));
        m.insert("cooldown_until".into(), Value::from(self.cooldown_until));
        m.insert("last_error".into(), Value::String(self.last_error.clone()));
        if !self.source.is_empty() {
            m.insert("source".into(), Value::String(self.source.clone()));
        }
        Value::Object(m)
    }

    /// 从落盘 JSON 读出账号（容错：缺字段用默认值）。
    pub fn from_json(v: &Value) -> Account {
        let mut a = Account::new_empty();
        let obj = match v.as_object() {
            Some(o) => o,
            None => return a,
        };
        a.id = obj.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.name = obj.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.phone = obj.get("phone").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.user_id = obj.get("user_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.refresh_token = obj
            .get("authorization")
            .and_then(|x| x.get("refresh_token"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        a.access_token = obj
            .get("authorization")
            .and_then(|x| x.get("access_token"))
            .and_then(|x| x.as_str())
            .or_else(|| obj.get("access_token").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        a.expires_at = obj.get("expires_at").and_then(|x| x.as_i64()).unwrap_or(0);
        a.enabled = obj.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
        a.priority = obj.get("priority").and_then(|x| x.as_i64()).unwrap_or(100);
        a.last_refresh_at = obj.get("last_refresh_at").and_then(|x| x.as_i64()).unwrap_or(0);
        a.cooldown_until = obj.get("cooldown_until").and_then(|x| x.as_i64()).unwrap_or(0);
        a.last_error = obj.get("last_error").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.points = obj.get("points").cloned();
        a.source = obj.get("source").and_then(|x| x.as_str()).unwrap_or("").to_string();
        const KNOWN: [&str; 13] = [
            "id",
            "name",
            "phone",
            "user_id",
            "authorization",
            "access_token",
            "expires_at",
            "enabled",
            "priority",
            "last_refresh_at",
            "cooldown_until",
            "last_error",
            "source",
        ];
        for (k, val) in obj {
            if !KNOWN.contains(&k.as_str()) {
                a.extra.insert(k.clone(), val.clone());
            }
        }
        if a.expires_at == 0 {
            a.expires_at = jwt::expiry_ms(&a.access_token);
        }
        if a.user_id.is_empty() {
            a.user_id = jwt::user_id(&a.access_token);
        }
        if a.name.is_empty() {
            a.name = if a.phone.is_empty() { a.id.clone() } else { a.phone.clone() };
        }
        a
    }

    /// 解析用户提供的「认证配置 JSON」→ 账号列表。
    ///
    /// 支持的形态：
    ///   1. `{"phone": "...", "authorization": {"access_token": "..."}, "points": {...}}`
    ///   2. `{"access_token": "...", ...}`
    ///   3. `{"accounts": [ {...}, {...} ]}`（一次导入多个账号）
    pub fn parse_import(content: &str, source: &str) -> Result<Vec<Account>> {
        let v: Value = serde_json::from_str(content).map_err(|e| anyhow!("解析 JSON 失败：{}", e))?;
        if let Some(list) = v.get("accounts").and_then(|a| a.as_array()) {
            let mut out = Vec::new();
            for (i, item) in list.iter().enumerate() {
                let mut acc = parse_single(item, source)?;
                if acc.id.is_empty() {
                    acc.id = format!("acct-{:02}", i);
                }
                out.push(acc);
            }
            if out.is_empty() {
                return Err(anyhow!("accounts 数组为空"));
            }
            return Ok(out);
        }
        let acc = parse_single(&v, source)?;
        Ok(vec![acc])
    }
}

fn parse_single(v: &Value, source: &str) -> Result<Account> {
    let obj = v.as_object().ok_or_else(|| anyhow!("认证配置必须是 JSON 对象"))?;
    let mut a = Account::new_empty();
    a.phone = obj
        .get("phone")
        .and_then(|x| x.as_str())
        .or_else(|| obj.get("phone_number").and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    a.access_token = obj
        .get("authorization")
        .and_then(|x| x.get("access_token"))
        .and_then(|x| x.as_str())
        .or_else(|| obj.get("access_token").and_then(|x| x.as_str()))
        .or_else(|| obj.get("token").and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    a.refresh_token = obj
        .get("authorization")
        .and_then(|x| x.get("refresh_token"))
        .and_then(|x| x.as_str())
        .or_else(|| obj.get("refresh_token").and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    if a.access_token.is_empty() {
        return Err(anyhow!("认证配置里没有 access_token（authorization.access_token）"));
    }
    a.points = obj.get("points").cloned();
    a.name = obj.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if a.name.is_empty() {
        a.name = if a.phone.is_empty() { source.to_string() } else { a.phone.clone() };
    }
    a.user_id = obj.get("user_id").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if a.user_id.is_empty() {
        a.user_id = jwt::user_id(&a.access_token);
    }
    a.expires_at = obj
        .get("expires_at")
        .and_then(|x| x.as_i64())
        .unwrap_or_else(|| jwt::expiry_ms(&a.access_token));
    a.enabled = obj.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
    a.priority = obj.get("priority").and_then(|x| x.as_i64()).unwrap_or(100);
    a.source = source.to_string();
    if a.id.is_empty() {
        a.id = derive_id(&a);
    }
    const KNOWN: [&str; 10] = [
        "id",
        "name",
        "phone",
        "phone_number",
        "user_id",
        "authorization",
        "access_token",
        "refresh_token",
        "token",
        "expires_at",
    ];
    for (k, val) in obj {
        if !KNOWN.contains(&k.as_str()) {
            a.extra.insert(k.clone(), val.clone());
        }
    }
    Ok(a)
}

/// 由手机号 / user_id / token 派生稳定 id。
fn derive_id(a: &Account) -> String {
    let digits: String = a.phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        return format!("acct-{}", digits);
    }
    if !a.user_id.is_empty() {
        return format!("user-{}", a.user_id);
    }
    format!("acct-{}", jwt::tail(&a.access_token).to_lowercase())
}

/// 账号的只读快照（面板展示用，不含完整 token）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct AccountView {
    pub id: String,
    pub name: String,
    pub phone: String,
    pub user_id: String,
    pub enabled: bool,
    pub priority: i64,
    pub token_tail: String,
    pub expires_at: i64,
    pub expires_in_seconds: i64,
    pub expired: bool,
    pub cooldown_until: i64,
    pub last_refresh_at: i64,
    pub last_error: String,
    pub has_refresh_token: bool,
    pub source: String,
    pub points: Option<Value>,
    /// 是否为当前手动选中的账号
    pub active: bool,
}
