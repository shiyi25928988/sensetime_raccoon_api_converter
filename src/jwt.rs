use base64::Engine;
use serde_json::Value;

/// 解码 JWT payload（不验签，只读取字段）。
pub fn payload(token: &str) -> Option<Value> {
    let token = token.trim().trim_start_matches("Bearer ").trim();
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let body = parts.next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(body.as_bytes()))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// JWT 的 exp（秒）→ 毫秒；解析不出返回 0（未知）。
pub fn expiry_ms(token: &str) -> i64 {
    let p = match payload(token) {
        Some(p) => p,
        None => return 0,
    };
    p.get("exp")
        .and_then(|v| v.as_f64())
        .filter(|v| *v > 0.0)
        .map(|v| (v * 1000.0) as i64)
        .unwrap_or(0)
}

/// 从 JWT 里取一个字符串型 claim。
pub fn claim_str(token: &str, keys: &[&str]) -> String {
    let p = match payload(token) {
        Some(p) => p,
        None => return String::new(),
    };
    for key in keys {
        if let Some(Value::String(s)) = p.get(*key) {
            if !s.is_empty() {
                return s.clone();
            }
        }
    }
    for key in keys {
        if let Some(v) = p.get(*key) {
            if let Some(n) = v.as_i64() {
                if n != 0 {
                    return n.to_string();
                }
            }
        }
    }
    String::new()
}

/// 用户 id：优先 user_id 系列，其次 sub / sid。
pub fn user_id(token: &str) -> String {
    let v = claim_str(token, &["user_id", "userId", "uid", "userID"]);
    if !v.is_empty() {
        return v;
    }
    let v = claim_str(token, &["sub", "sid"]);
    if v.is_empty() {
        String::new()
    } else if let Some(rest) = v.strip_prefix("pu-").or_else(|| v.strip_prefix("set-")) {
        rest.to_string()
    } else {
        v
    }
}

/// token 尾 4 位（面板展示用，不泄露完整 token）。
pub fn tail(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 4 {
        return token.to_string();
    }
    chars[chars.len() - 4..].iter().collect()
}
