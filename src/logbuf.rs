use crate::account::mask_id;
use serde_json::Value;
use std::collections::VecDeque;

/// 一条请求日志。
#[derive(Clone, Debug)]
pub struct RequestLog {
    pub time: String,
    pub method: String,
    pub path: String,
    pub model: String,
    pub client_model: String,
    pub account: String,
    pub status: u16,
    pub stream: bool,
    pub duration_ms: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub reasoning_tokens: i64,
    pub error: String,
}

impl RequestLog {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "time": self.time,
            "method": self.method,
            "path": self.path,
            "model": self.model,
            "client_model": self.client_model,
            "account": mask_id(&self.account),
            "status": self.status,
            "stream": self.stream,
            "duration_ms": self.duration_ms,
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "error": self.error,
        })
    }
}

/// 最近请求的环形缓冲。
pub struct LogBuffer {
    items: std::sync::Mutex<VecDeque<RequestLog>>,
    capacity: usize,
    access_log: bool,
}

impl LogBuffer {
    pub fn new(capacity: usize, access_log: bool) -> LogBuffer {
        LogBuffer {
            items: std::sync::Mutex::new(VecDeque::with_capacity(capacity.min(1024))),
            capacity,
            access_log,
        }
    }

    pub fn access_enabled(&self) -> bool {
        self.access_log
    }

    pub fn add(&self, entry: RequestLog) {
        let mut g = self.items.lock().unwrap();
        g.push_back(entry);
        while g.len() > self.capacity {
            g.pop_front();
        }
    }

    /// 拷贝缓冲里的全部记录（统计聚合用，保留结构化字段）。
    pub fn snapshot(&self) -> Vec<RequestLog> {
        let g = self.items.lock().unwrap();
        g.iter().cloned().collect()
    }

    /// 缓冲区容量（统计窗口上限）。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn last(&self, limit: usize) -> Vec<Value> {
        let g = self.items.lock().unwrap();
        let skip = g.len().saturating_sub(limit);
        g.iter().skip(skip).rev().map(|e| e.to_json()).collect()
    }
}
