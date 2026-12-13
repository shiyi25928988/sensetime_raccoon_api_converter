use crate::logx;
use crate::upstream::{Model, Upstream};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

/// 目录缓存格式版本（改动字段含义时 +1，旧缓存自动作废）。
const CACHE_VERSION: i64 = 2;

/// 模型目录缓存：内存（TTL）→ 持久化文件 → 空。
pub struct Catalog {
    models: RwLock<Vec<Model>>,
    source: Mutex<String>,
    refreshed_at: Mutex<i64>,
    in_flight: Mutex<bool>,
    ttl_secs: u64,
    cache_file: std::path::PathBuf,
    upstream: Arc<Upstream>,
}

impl Catalog {
    pub async fn new(
        ttl_secs: u64,
        cache_file: std::path::PathBuf,
        upstream: Arc<Upstream>,
    ) -> Arc<Catalog> {
        let c = Arc::new(Catalog {
            models: RwLock::new(Vec::new()),
            source: Mutex::new("empty".into()),
            refreshed_at: Mutex::new(0),
            in_flight: Mutex::new(false),
            ttl_secs,
            cache_file,
            upstream,
        });
        c.load_cache().await;
        c
    }

    async fn load_cache(self: &Arc<Self>) {
        let data = match std::fs::read_to_string(&self.cache_file) {
            Ok(d) => d,
            Err(_) => return,
        };
        let v: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => return,
        };
        // 缓存格式版本：字段含义调整后旧缓存作废，重新向上游拉。
        if v.get("version").and_then(|x| x.as_i64()) != Some(CACHE_VERSION) {
            return;
        }
        let mut models = Vec::new();
        if let Some(list) = v.get("models").and_then(|m| m.as_array()) {
            for m in list {
                models.push(Model {
                    id: m.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    display_name: m.get("display_name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    description: m.get("description").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    tags: m
                        .get("tags")
                        .and_then(|x| x.as_array())
                        .map(|a| a.iter().filter_map(|t| t.as_str().map(|s| s.to_string())).collect())
                        .unwrap_or_default(),
                    max_input_tokens: m.get("max_input_tokens").and_then(|x| x.as_i64()),
                    max_output_tokens: m.get("max_output_tokens").and_then(|x| x.as_i64()),
                    billing_multiplier: m.get("billing_multiplier").and_then(|x| x.as_f64()),
                    billing_effective_multiplier: m.get("billing_effective_multiplier").and_then(|x| x.as_f64()),
                    visible: m.get("visible").and_then(|x| x.as_bool()).unwrap_or(true),
                });
            }
        }
        if models.is_empty() {
            return;
        }
        let refreshed_at = v.get("refreshed_at").and_then(|x| x.as_i64()).unwrap_or(0);
        *self.source.lock().await = "cache".into();
        *self.refreshed_at.lock().await = refreshed_at;
        *self.models.write().await = models;
    }

    pub async fn refresh(&self, token: &str) -> Result<usize, String> {
        {
            let mut f = self.in_flight.lock().await;
            if *f {
                return Ok(self.models.read().await.len());
            }
            *f = true;
        }
        let result = self.upstream.fetch_catalog(token).await;
        {
            let mut f = self.in_flight.lock().await;
            *f = false;
        }
        match result {
            Ok(models) if !models.is_empty() => {
                let count = models.len();
                *self.models.write().await = models.clone();
                *self.source.lock().await = "remote".into();
                *self.refreshed_at.lock().await = now_ms();
                self.save_cache(&models);
                Ok(count)
            }
            Ok(_) => Err("上游返回的模型目录为空".into()),
            Err(e) => {
                logx::warn(&format!("[catalog] 远程目录拉取失败：{}", e));
                Err(e.to_string())
            }
        }
    }

    fn save_cache(&self, models: &[Model]) {
        if self.cache_file.as_os_str().is_empty() {
            return;
        }
        let payload = json!({ "version": CACHE_VERSION, "models": models, "refreshed_at": now_ms() });
        if let Some(parent) = self.cache_file.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp = self.cache_file.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&payload).unwrap_or_default().as_bytes()).is_ok() {
            if std::fs::rename(&tmp, &self.cache_file).is_err() {
                let _ = std::fs::remove_file(&self.cache_file);
                let _ = std::fs::rename(&tmp, &self.cache_file);
            }
        }
    }

    pub async fn models(&self) -> Vec<Model> {
        self.models.read().await.clone()
    }

    pub async fn count(&self) -> usize {
        self.models.read().await.len()
    }

    pub async fn source(&self) -> String {
        self.source.lock().await.clone()
    }

    pub async fn refreshed_at(&self) -> i64 {
        *self.refreshed_at.lock().await
    }

    pub async fn has(&self, id: &str) -> bool {
        self.models.read().await.iter().any(|m| m.id == id)
    }

    /// TTL 到期时后台异步刷新（不阻塞请求）。
    pub async fn maybe_refresh(self: &Arc<Self>, token: &str) {
        if self.ttl_secs == 0 {
            return;
        }
        let refreshed = *self.refreshed_at.lock().await;
        if refreshed > 0 && now_ms() - refreshed < (self.ttl_secs as i64) * 1000 {
            return;
        }
        let cat = Arc::clone(self);
        let tok = token.to_string();
        tokio::spawn(async move {
            let _ = cat.refresh(&tok).await;
        });
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
