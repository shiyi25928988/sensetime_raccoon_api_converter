//! 会话 → 账号的粘性映射（hub 语义）。
//!
//! 文件 `data/sessions.json`：`{"version":1,"sessions":{"<sid>":{"account_id":"n3","created_at":<ms>}}}`。
//! 数据量很小，用 JSON 文件 + 临时文件 rename 原子写，不引入 sqlite。
//! 同一 session id 在有效期内恒拿同一账号；`created_at` 起 `ttl` 后过期。

use crate::logx;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// session id 最大长度（超出视为无效）。
const MAX_SID_LEN: usize = 256;

struct Inner {
    sessions: HashMap<String, (String, i64)>,
    dirty: bool,
}

pub struct Sessions {
    inner: RwLock<Inner>,
    /// 串行化「查映射 → 选号 → 写映射」，避免并发请求为同一 session 重复建映射。
    pick_lock: tokio::sync::Mutex<()>,
    file: PathBuf,
    ttl_ms: i64,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// session id 归一化：trim、非空、长度 ≤ 256；不合法返回 None（调用方按「无 session」处理）。
pub fn normalize(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.chars().count() > MAX_SID_LEN {
        return None;
    }
    Some(s.to_string())
}

/// 日志用：session id 只记 FNV-1a 哈希前 10 位，不落原文。
pub fn hash_for_log(sid: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in sid.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:010x}", (h >> 24) & 0xffffffffff)
}

impl Sessions {
    /// 从文件加载；文件不存在或损坏则空集启动。
    pub fn load(file: PathBuf, ttl_seconds: u64) -> Sessions {
        let mut sessions = HashMap::new();
        if let Ok(data) = std::fs::read_to_string(&file) {
            match serde_json::from_str::<Value>(&data) {
                Ok(v) => {
                    if let Some(map) = v.get("sessions").and_then(|s| s.as_object()) {
                        for (sid, item) in map {
                            let (Some(account_id), Some(created_at)) = (
                                item.get("account_id").and_then(|a| a.as_str()),
                                item.get("created_at").and_then(|c| c.as_i64()),
                            ) else {
                                continue;
                            };
                            sessions.insert(sid.clone(), (account_id.to_string(), created_at));
                        }
                    }
                }
                Err(e) => logx::warn(&format!("[sessions] 警告：解析会话文件失败：{}", e)),
            }
        }
        Sessions {
            inner: RwLock::new(Inner { sessions, dirty: false }),
            pick_lock: tokio::sync::Mutex::new(()),
            file,
            ttl_ms: (ttl_seconds as i64) * 1000,
        }
    }

    fn expired(&self, created_at: i64) -> bool {
        created_at <= 0 || now_ms() - created_at >= self.ttl_ms
    }

    /// 查映射：不存在或已过期返回 None（过期的顺手清掉，不单独落盘）。
    pub fn get(&self, sid: &str) -> Option<String> {
        let mut inner = self.inner.write().ok()?;
        if let Some((account_id, created_at)) = inner.sessions.get(sid) {
            if !self.expired(*created_at) {
                return Some(account_id.clone());
            }
            inner.sessions.remove(sid);
        }
        None
    }

    /// 每个账号当前的有效绑定数（过期的不计）。
    pub fn load_counts(&self) -> HashMap<String, usize> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.sessions.retain(|_, (_, created_at)| !self.expired(*created_at));
        let mut counts: HashMap<String, usize> = HashMap::new();
        for (account_id, _) in inner.sessions.values() {
            *counts.entry(account_id.clone()).or_insert(0) += 1;
        }
        counts
    }

    /// 写入 / 更新映射（upsert）：`created_at` 置为当前时间并落盘。
    pub fn bind(&self, sid: &str, account_id: &str) {
        {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            inner.sessions.insert(sid.to_string(), (account_id.to_string(), now_ms()));
            inner.dirty = true;
        }
        self.save();
    }

    /// 解除映射（账号不可用时调用，下次请求重新分配）。
    pub fn unbind(&self, sid: &str) {
        {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            if inner.sessions.remove(sid).is_none() {
                return;
            }
            inner.dirty = true;
        }
        self.save();
    }

    /// 清掉过期映射，返回清理条数。
    pub fn purge(&self) -> usize {
        let removed = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let before = inner.sessions.len();
            inner.sessions.retain(|_, (_, created_at)| !self.expired(*created_at));
            let removed = before - inner.sessions.len();
            if removed > 0 {
                inner.dirty = true;
            }
            removed
        };
        self.save();
        removed
    }

    /// 落盘（临时文件 + rename）。
    pub fn save(&self) {
        let payload = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            if !inner.dirty {
                return;
            }
            let mut map = serde_json::Map::new();
            for (sid, (account_id, created_at)) in inner.sessions.iter() {
                map.insert(sid.clone(), json!({ "account_id": account_id, "created_at": created_at }));
            }
            inner.dirty = false;
            json!({ "version": 1, "sessions": Value::Object(map) })
        };
        if let Err(e) = write_atomic(&self.file, &payload) {
            logx::warn(&format!("[sessions] 警告：写回会话文件失败：{}", e));
        }
    }

    /// 串行化选号用的锁（调用方在持锁期间完成「查映射 → 选号 → bind」）。
    pub fn pick_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.pick_lock
    }
}

fn write_atomic(file: &Path, payload: &Value) -> Result<()> {
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = file.with_extension("json.tmp");
    let mut data = serde_json::to_string_pretty(payload)?;
    data.push('\n');
    std::fs::write(&tmp, data.as_bytes())?;
    // Windows 下 rename 不能覆盖已存在文件：先删再改名。
    if std::fs::rename(&tmp, file).is_err() {
        let _ = std::fs::remove_file(file);
        std::fs::rename(&tmp, file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rules() {
        assert_eq!(normalize(Some("  abc  ")), Some("abc".into()));
        assert_eq!(normalize(Some("   ")), None);
        assert_eq!(normalize(None), None);
        let long = "x".repeat(257);
        assert_eq!(normalize(Some(&long)), None);
    }
}
