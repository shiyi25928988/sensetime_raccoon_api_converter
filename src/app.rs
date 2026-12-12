use crate::catalog::Catalog;
use crate::checkin::Checkin;
use crate::config::Config;
use crate::logbuf::LogBuffer;
use crate::pool::Pool;
use crate::upstream::Upstream;
use std::sync::{Arc, RwLock};

/// 所有 handler 共享的状态。
#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    /// 运行时生效的 API Key（面板可生成/关闭；空串表示不校验）。
    pub api_key: Arc<RwLock<String>>,
    /// 启动时使用的配置文件路径（面板回写 api_key 用）。
    pub config_path: String,
    pub pool: Arc<Pool>,
    pub upstream: Arc<Upstream>,
    pub catalog: Arc<Catalog>,
    pub logs: Arc<LogBuffer>,
    pub checkin: Arc<Checkin>,
    pub version: String,
    pub started_at: String,
    pub started_at_ms: i64,
}

impl AppState {
    pub fn uptime_seconds(&self) -> i64 {
        ((now_ms() - self.started_at_ms) / 1000).max(0)
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
