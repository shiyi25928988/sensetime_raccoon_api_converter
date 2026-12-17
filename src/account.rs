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
    /// 登录密码（明文落盘在 data/accounts.json，接口与日志都不回显）
    pub password: String,
    /// 是否在轮转池内（面板可切换；配置 pool_exclude_ids 还可按 id 排除）
    pub in_pool: bool,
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
            password: String::new(),
            in_pool: true,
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
        if !self.password.is_empty() {
            m.insert("password".into(), Value::String(self.password.clone()));
        }
        m.insert("in_pool".into(), Value::Bool(self.in_pool));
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
        a.password = obj.get("password").and_then(|x| x.as_str()).unwrap_or("").to_string();
        a.in_pool = obj.get("in_pool").and_then(|x| x.as_bool()).unwrap_or(true);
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
        const KNOWN: [&str; 15] = [
            "id",
            "name",
            "phone",
            "password",
            "in_pool",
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
        let v: Value = match serde_json::from_str(content) {
            Ok(v) => v,
            // 整体不是合法 JSON：按「每行一个 JSON」再试一次。
            Err(e) => return Account::parse_jsonl(content, source).map_err(|_| anyhow!("解析 JSON 失败：{}", e)),
        };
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

    /// 解析 JSONL：每行一个 JSON 对象（`nickname`、`credential.{phone,password,access_token,refresh_token}`），
    /// 行号即 id（`n0, n1, …`）。空行跳过。
    pub fn parse_jsonl(content: &str, source: &str) -> Result<Vec<Account>> {
        let mut out = Vec::new();
        for (i, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line)
                .map_err(|e| anyhow!("第 {} 行不是合法 JSON：{}", i + 1, e))?;
            let obj = v.as_object().ok_or_else(|| anyhow!("第 {} 行不是 JSON 对象", i + 1))?;
            let cred = obj.get("credential").and_then(|c| c.as_object());
            let field = |k: &str| {
                cred.and_then(|c| c.get(k))
                    .or_else(|| obj.get(k))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            let mut a = Account::new_empty();
            a.id = format!("n{}", i);
            a.phone = field("phone");
            a.password = field("password");
            a.access_token = field("access_token");
            a.refresh_token = field("refresh_token");
            if a.phone.is_empty() || (a.access_token.is_empty() && a.password.is_empty()) {
                return Err(anyhow!("第 {} 行缺少 phone 或 access_token/password", i + 1));
            }
            a.name = obj.get("nickname").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if a.name.is_empty() {
                a.name = a.id.clone();
            }
            a.expires_at = jwt::expiry_ms(&a.access_token);
            a.user_id = jwt::user_id(&a.access_token);
            a.source = source.to_string();
            out.push(a);
        }
        if out.is_empty() {
            return Err(anyhow!("JSONL 里没有账号"));
        }
        Ok(out)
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
    a.password = obj
        .get("password")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    a.in_pool = obj.get("in_pool").and_then(|x| x.as_bool()).unwrap_or(true);
    // 有手机号 + 密码即可导入：token 由首次密码重登获得。
    if a.access_token.is_empty() && (a.phone.is_empty() || a.password.is_empty()) {
        return Err(anyhow!(
            "认证配置里没有 access_token（authorization.access_token），也没有 phone + password"
        ));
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
    const KNOWN: [&str; 12] = [
        "id",
        "name",
        "phone",
        "phone_number",
        "password",
        "in_pool",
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

/// 手机号脱敏：前 3 位 + `****` + 后 4 位（不足 8 位只留 `****`）。日志里一律用它。
pub fn mask_phone(phone: &str) -> String {
    let chars: Vec<char> = phone.chars().collect();
    if chars.len() < 8 {
        return "****".to_string();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}****{}", head, tail)
}

/// 账号 id 的对外形态（日志、接口响应、错误信息）：由手机号派生的 id（`acct-<手机号>`）
/// 把手机号部分脱敏，其余（`n3`、`user-xxx`）原样。
pub fn mask_id(id: &str) -> String {
    match id.strip_prefix("acct-") {
        Some(rest) if rest.chars().all(|c| c.is_ascii_digit()) => format!("acct-{}", mask_phone(rest)),
        _ => id.to_string(),
    }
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
    /// 是否在池内（enabled && in_pool && 不在 pool_exclude_ids 里）
    pub in_pool_effective: bool,
    /// 是否存有密码（不回显密码本身）
    pub has_password: bool,
    /// 当前绑定到该账号的有效会话数
    pub sessions: usize,
    /// 对外展示用的 id（旧格式 `acct-<手机号>` 已脱敏）
    pub id_label: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_id_hides_phone_in_legacy_ids() {
        assert_eq!(mask_id("acct-13812345678"), "acct-138****5678");
        assert_eq!(mask_id("n3"), "n3");
        assert_eq!(mask_id("user-12345"), "user-12345");
        assert_eq!(mask_id(""), "");
    }
}
