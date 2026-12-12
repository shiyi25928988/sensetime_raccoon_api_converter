use crate::account::AccountView;
use crate::logx;
use crate::pool::Pool;
use crate::upstream::Upstream;
use chrono::{Local, NaiveTime};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

/// 签到历史条目。
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub date: String,
    pub success: bool,
    pub points: i64,
    pub msg: String,
    pub at: i64,
}

/// 某账号的签到状态。
#[derive(Clone, Debug, Default)]
pub struct AccountState {
    pub last_date: String,
    pub last_success_at: i64,
    pub last_msg: String,
    pub last_error: String,
    pub attempts_today: u32,
    pub history: Vec<HistoryEntry>,
}

#[derive(Default)]
pub struct State {
    pub accounts: std::collections::HashMap<String, AccountState>,
}

pub struct Checkin {
    pub enabled: bool,
    pub time: String,
    pub on_start: bool,
    pub verify_bills: bool,
    pub bills_limit: u64,
    pub retry_interval_minutes: u64,
    pub max_attempts_per_day: u64,
    pub history_file: std::path::PathBuf,
    pub history_days: u64,
    pub spacing_ms: u64,
    pub upstream: Arc<Upstream>,
    pub pool: Arc<Pool>,
    state: Mutex<State>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

impl Checkin {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        enabled: bool,
        time: String,
        on_start: bool,
        verify_bills: bool,
        bills_limit: u64,
        retry_interval_minutes: u64,
        max_attempts_per_day: u64,
        history_file: std::path::PathBuf,
        history_days: u64,
        spacing_ms: u64,
        upstream: Arc<Upstream>,
        pool: Arc<Pool>,
    ) -> Arc<Checkin> {
        let svc = Arc::new(Checkin {
            enabled,
            time,
            on_start,
            verify_bills,
            bills_limit,
            retry_interval_minutes,
            max_attempts_per_day,
            history_file,
            history_days,
            spacing_ms,
            upstream,
            pool,
            state: Mutex::new(State::default()),
        });
        svc.load().await;
        svc
    }

    async fn load(&self) {
        let data = match std::fs::read_to_string(&self.history_file) {
            Ok(d) => d,
            Err(_) => return,
        };
        let v: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut st = self.state.lock().await;
        if let Some(accounts) = v.get("accounts").and_then(|a| a.as_object()) {
            for (id, av) in accounts {
                let mut s = AccountState::default();
                s.last_date = av.get("last_date").and_then(|x| x.as_str()).unwrap_or("").to_string();
                s.last_success_at = av.get("last_success_at").and_then(|x| x.as_i64()).unwrap_or(0);
                s.last_msg = av.get("last_msg").and_then(|x| x.as_str()).unwrap_or("").to_string();
                s.last_error = av.get("last_error").and_then(|x| x.as_str()).unwrap_or("").to_string();
                s.attempts_today = av.get("attempts_today").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                if let Some(h) = av.get("history").and_then(|x| x.as_array()) {
                    for e in h {
                        s.history.push(HistoryEntry {
                            date: e.get("date").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            success: e.get("success").and_then(|x| x.as_bool()).unwrap_or(false),
                            points: e.get("points").and_then(|x| x.as_i64()).unwrap_or(0),
                            msg: e.get("msg").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            at: e.get("at").and_then(|x| x.as_i64()).unwrap_or(0),
                        });
                    }
                }
                st.accounts.insert(id.clone(), s);
            }
        }
    }

    async fn save(&self) {
        let payload = {
            let st = self.state.lock().await;
            let mut accounts = serde_json::Map::new();
            for (id, s) in &st.accounts {
                let hist: Vec<Value> = s
                    .history
                    .iter()
                    .map(|h| {
                        json!({
                            "date": h.date,
                            "success": h.success,
                            "points": h.points,
                            "msg": h.msg,
                            "at": h.at,
                        })
                    })
                    .collect();
                accounts.insert(
                    id.clone(),
                    json!({
                        "last_date": s.last_date,
                        "last_success_at": s.last_success_at,
                        "last_msg": s.last_msg,
                        "last_error": s.last_error,
                        "attempts_today": s.attempts_today,
                        "history": hist,
                    }),
                );
            }
            json!({ "accounts": accounts })
        };
        if let Some(parent) = self.history_file.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp = self.history_file.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&payload).unwrap_or_default().as_bytes()).is_ok() {
            if std::fs::rename(&tmp, &self.history_file).is_err() {
                let _ = std::fs::remove_file(&self.history_file);
                let _ = std::fs::rename(&tmp, &self.history_file);
            }
        }
    }

    /// 触发所有启用账号的签到。
    pub async fn check_all(&self) {
        let views = self.pool.views().await;
        let mut first = true;
        for v in views {
            if !v.enabled {
                continue;
            }
            if !first && self.spacing_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.spacing_ms)).await;
            }
            first = false;
            self.check_account(&v).await;
        }
    }

    async fn check_account(&self, v: &AccountView) {
        let day = today();
        {
            let mut st = self.state.lock().await;
            let s = st.accounts.entry(v.id.clone()).or_default();
            if s.last_date != day {
                s.attempts_today = 0;
                s.last_date = day.clone();
            }
            let already = s.history.iter().any(|h| h.date == day && h.success);
            let exhausted = s.attempts_today as u64 >= self.max_attempts_per_day;
            if already || exhausted {
                return;
            }
            s.attempts_today += 1;
        }
        let token = match self.pool.token(&v.id, false).await {
            Ok(t) => t,
            Err(e) => {
                self.record_failure(&v.id, &day, &format!("刷新 token 失败：{}", e)).await;
                return;
            }
        };
        match self.upstream.claim_daily_grant(&token).await {
            Ok(grant) => self.finish_success(v, &day, grant).await,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("401") {
                    if let Ok(t2) = self.pool.token(&v.id, true).await {
                        if let Ok(g2) = self.upstream.claim_daily_grant(&t2).await {
                            self.finish_success(v, &day, g2).await;
                            return;
                        }
                    }
                }
                self.record_failure(&v.id, &day, &format!("触发发放失败：{}", msg)).await;
            }
        }
    }

    async fn finish_success(&self, v: &AccountView, day: &str, _grant: Value) {
        let mut points = 0i64;
        let mut msg = "已触发每日积分发放".to_string();
        if self.verify_bills {
            let token = match self.pool.token(&v.id, false).await {
                Ok(t) => t,
                Err(e) => {
                    self.record_failure(&v.id, day, &format!("账单核对失败：{}", e)).await;
                    return;
                }
            };
            let bills = match self.upstream.bills(&token, self.bills_limit).await {
                Ok(b) => b,
                Err(e) => {
                    self.record_failure(&v.id, day, &format!("账单核对失败：{}", e)).await;
                    return;
                }
            };
            points = bills
                .iter()
                .filter(|b| b.points > 0 && b.created_at.len() >= 10 && b.created_at[..10] == *day)
                .map(|b| b.points)
                .sum();
            if points <= 0 {
                self.record_failure(&v.id, day, "今日未见积分入账").await;
                return;
            }
            msg = format!("今日积分 +{}", points);
        }
        {
            let mut st = self.state.lock().await;
            let s = st.accounts.entry(v.id.clone()).or_default();
            s.last_date = day.to_string();
            s.last_success_at = now_ms();
            s.last_msg = msg.clone();
            s.last_error = String::new();
            s.history.push(HistoryEntry {
                date: day.to_string(),
                success: true,
                points,
                msg: msg.clone(),
                at: now_ms(),
            });
            let keep = self.history_days as usize;
            if s.history.len() > keep {
                let drop = s.history.len() - keep;
                s.history.drain(0..drop);
            }
        }
        self.save().await;
        logx::info(&format!("[Checkin] 账号 {} {}", v.id, msg));
    }

    async fn record_failure(&self, id: &str, day: &str, reason: &str) {
        {
            let mut st = self.state.lock().await;
            let s = st.accounts.entry(id.to_string()).or_default();
            s.last_date = day.to_string();
            s.last_msg = reason.to_string();
            s.last_error = reason.to_string();
            s.history.push(HistoryEntry {
                date: day.to_string(),
                success: false,
                points: 0,
                msg: reason.to_string(),
                at: now_ms(),
            });
            let keep = self.history_days as usize;
            if s.history.len() > keep {
                let drop = s.history.len() - keep;
                s.history.drain(0..drop);
            }
        }
        self.save().await;
        logx::warn(&format!("[Checkin] 账号 {} 签到失败：{}", id, reason));
    }

    /// 后台调度循环。
    pub async fn run(self: Arc<Self>) {
        if !self.enabled {
            return;
        }
        logx::info(&format!(
            "[Checkin] 已启用：每日 {} 执行，on_start={} verify_bills={}",
            self.time, self.on_start, self.verify_bills
        ));
        if self.on_start {
            self.check_all().await;
        }
        loop {
            let secs = self.next_delay_secs().await;
            tokio::time::sleep(std::time::Duration::from_secs(secs.max(1) as u64)).await;
            self.check_all().await;
        }
    }

    fn parse_clock(&self) -> NaiveTime {
        let mut parts = self.time.split(':');
        let h: u32 = parts.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
        let m: u32 = parts.next().and_then(|x| x.trim().parse().ok()).unwrap_or(1);
        NaiveTime::from_hms_opt(h.min(23), m.min(59), 0).unwrap_or_else(|| {
            NaiveTime::from_hms_opt(0, 1, 0).unwrap_or(NaiveTime::MIN)
        })
    }

    async fn next_delay_secs(&self) -> i64 {
        let now = Local::now();
        let t = self.parse_clock();
        let today_at = now
            .date_naive()
            .and_time(t)
            .and_local_timezone(Local)
            .map(|d| d.timestamp())
            .single()
            .unwrap_or(now.timestamp() + 60);
        let mut next = today_at;
        if next <= now.timestamp() {
            let tomorrow = now.date_naive() + chrono::Duration::days(1);
            next = tomorrow
                .and_time(t)
                .and_local_timezone(Local)
                .map(|d| d.timestamp())
                .single()
                .unwrap_or(now.timestamp() + 86_400);
        }
        // 当天失败账号的重试时间更早时，先重试。
        if self.retry_interval_minutes > 0 {
            let st = self.state.lock().await;
            let day = today();
            for s in st.accounts.values() {
                if s.last_date != day || s.attempts_today == 0 {
                    continue;
                }
                if s.attempts_today as u64 >= self.max_attempts_per_day {
                    continue;
                }
                if s.history.iter().any(|h| h.date == day && h.success) {
                    continue;
                }
                let last_attempt = s.history.iter().rev().find(|h| h.date == day).map(|h| h.at).unwrap_or(0);
                if last_attempt == 0 {
                    continue;
                }
                let candidate = last_attempt / 1000 + (self.retry_interval_minutes as i64) * 60;
                if candidate < next && candidate > now.timestamp() {
                    next = candidate;
                }
            }
        }
        (next - now.timestamp()).max(1)
    }

    /// 签到视图（面板用）。
    pub async fn views(&self) -> Vec<Value> {
        let pool_views = self.pool.views().await;
        let day = today();
        let st = self.state.lock().await;
        let mut out = Vec::new();
        for pv in pool_views {
            let mut v = json!({
                "id": pv.id,
                "name": pv.name,
                "history": [],
            });
            if let Some(s) = st.accounts.get(&pv.id) {
                v["last_date"] = json!(s.last_date);
                v["last_success_at"] = json!(s.last_success_at);
                v["last_msg"] = json!(s.last_msg);
                v["attempts_today"] = json!(s.attempts_today);
                v["last_error"] = json!(s.last_error);
                let hist: Vec<Value> = s
                    .history
                    .iter()
                    .rev()
                    .map(|h| {
                        json!({
                            "date": h.date,
                            "success": h.success,
                            "points": h.points,
                            "msg": h.msg,
                            "at": h.at,
                        })
                    })
                    .collect();
                v["history"] = json!(hist);
                let mut skipped = "";
                if let Some(entry) = s.history.iter().rev().find(|h| h.date == day) {
                    v["today"] = json!({
                        "success": entry.success,
                        "points": entry.points,
                        "msg": entry.msg,
                    });
                    if entry.success {
                        skipped = "今天已成功";
                    }
                } else if s.last_date == day && s.attempts_today as u64 >= self.max_attempts_per_day {
                    skipped = "今日尝试次数已达上限";
                }
                v["skipped_reason"] = json!(skipped);
            }
            out.push(v);
        }
        out
    }
}
