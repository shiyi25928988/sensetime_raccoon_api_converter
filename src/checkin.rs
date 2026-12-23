use crate::account::mask_id;
use crate::config::Checkin as CheckinConfig;
use crate::logx;
use crate::pool::Pool;
use chrono::{Local, NaiveTime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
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

/// 签到：Rust 只负责调度、每日幂等与历史落盘；真正领积分（过滑块）由 Python 脚本完成。
pub struct Checkin {
    pub enabled: bool,
    pub time: String,
    pub on_start: bool,
    pub retry_interval_minutes: u64,
    pub max_attempts_per_day: u64,
    pub history_file: std::path::PathBuf,
    pub history_days: u64,
    /// 运行签到脚本的解释器
    pub python: String,
    /// 签到脚本路径
    pub script: String,
    /// Chrome 可执行文件路径（空 = 脚本自动探测）
    pub chrome_path: String,
    /// 签到浏览器 UA（空 = 脚本按平台取）
    pub user_agent: String,
    /// 脚本整体超时（秒）
    pub timeout_seconds: u64,
    /// 脚本工作目录（空 = 服务当前目录）
    pub workdir: String,
    pub pool: Arc<Pool>,
    state: Mutex<State>,
    /// 是否有一轮签到正在进行（调度与面板「立即签到」互斥）
    running: AtomicBool,
}

/// 解析签到脚本路径。
///
/// `checkin.script` 默认是相对路径 `./scripts/claim_daily.py`，但服务的工作目录
/// 未必是项目根：常见部署布局是 `bin\xhx2api-rs.exe` + `scripts\claim_daily.py`，
/// 直接按当前目录解析会变成 `bin\scripts\claim_daily.py`（不存在），
/// Python 会以 exit=2「can't open file」退出，签到每天全部失败。这里按顺序回退：
///   1. 配置了 `checkin.workdir` → 该目录下找；
///   2. 服务当前工作目录下找；
///   3. exe 同目录、exe 上一级目录下找。
/// 全部找不到时原样返回，保留脚本自身的报错信息。
fn resolve_script_path(script: &str, workdir: &str) -> String {
    let p = std::path::Path::new(script);
    if p.is_absolute() {
        return script.to_string();
    }
    // 配了 workdir 时子进程会切过去，相对路径以 workdir 为基准。
    if !workdir.trim().is_empty() {
        let cand = std::path::Path::new(workdir).join(p);
        if cand.exists() {
            return cand.to_string_lossy().to_string();
        }
    } else if p.exists() {
        // 没配 workdir：子进程沿用服务当前工作目录，原样保留即可。
        return script.to_string();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let mut bases = vec![dir.to_path_buf()];
            if let Some(up) = dir.parent() {
                bases.push(up.to_path_buf());
            }
            for base in bases {
                let cand = base.join(p);
                if cand.exists() {
                    return cand.to_string_lossy().to_string();
                }
            }
        }
    }
    script.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 当前目录能命中时原样返回，保持既有行为。
    #[test]
    fn relative_hit_kept_as_is() {
        if std::path::Path::new("./Cargo.toml").exists() {
            assert_eq!(resolve_script_path("./Cargo.toml", ""), "./Cargo.toml");
        }
    }

    /// 找不到时原样返回，保留脚本自身的报错信息。
    #[test]
    fn missing_script_kept_as_is() {
        assert_eq!(
            resolve_script_path("./scripts/__no_such_script__.py", ""),
            "./scripts/__no_such_script__.py"
        );
    }
}

impl Checkin {
    pub async fn new(cfg: &CheckinConfig, pool: Arc<Pool>) -> Arc<Checkin> {
        let svc = Arc::new(Checkin {
            enabled: cfg.enabled,
            time: cfg.time.clone(),
            on_start: cfg.on_start,
            retry_interval_minutes: cfg.retry_interval_minutes,
            max_attempts_per_day: cfg.max_attempts_per_day,
            history_file: std::path::PathBuf::from(&cfg.history_file),
            history_days: cfg.history_days,
            python: cfg.python.clone(),
            script: cfg.script.clone(),
            chrome_path: cfg.chrome_path.clone(),
            user_agent: cfg.user_agent.clone(),
            timeout_seconds: cfg.timeout_seconds,
            workdir: cfg.workdir.clone(),
            pool,
            state: Mutex::new(State::default()),
            running: AtomicBool::new(false),
        });
        svc.load().await;
        svc
    }

    /// 占住「运行中」标志：已有签到在跑时返回 false。
    pub fn begin_run(&self) -> bool {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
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

    /// 触发所有启用账号的签到（调度入口；已有签到在跑则跳过）。
    pub async fn check_all(&self) {
        if !self.begin_run() {
            logx::info("[Checkin] 已有签到任务在运行，本次跳过");
            return;
        }
        self.run_once().await;
    }

    /// 跑一轮：账号列表经 stdin 交给脚本，逐行读回结果。
    ///
    /// 调用前必须已通过 `begin_run()` 占住运行标志，结束时释放。
    pub async fn run_once(&self) {
        let day = today();
        // 今天还没成功、且尝试次数未用完的启用账号（含池外）才交给脚本。
        let mut pending: Vec<String> = Vec::new();
        {
            let views = self.pool.views().await;
            let mut st = self.state.lock().await;
            for v in &views {
                if !v.enabled {
                    continue;
                }
                let s = st.accounts.entry(v.id.clone()).or_default();
                if s.last_date != day {
                    s.attempts_today = 0;
                    s.last_date = day.clone();
                }
                let already = s.history.iter().any(|h| h.date == day && h.success);
                if already || s.attempts_today as u64 >= self.max_attempts_per_day {
                    continue;
                }
                s.attempts_today += 1;
                pending.push(v.id.clone());
            }
        }
        if pending.is_empty() {
            logx::info("[Checkin] 没有需要签到的账号");
            self.running.store(false, Ordering::SeqCst);
            return;
        }

        // 先确保每个账号的 token 可用（为空 / 临期会自动密码重登）。
        let mut ready: Vec<String> = Vec::new();
        for id in &pending {
            match self.pool.token(id, false).await {
                Ok(t) if !t.is_empty() => ready.push(id.clone()),
                Ok(_) => self.record_failure(id, &day, "账号没有可用 token").await,
                Err(e) => self.record_failure(id, &day, &format!("获取 token 失败：{}", e)).await,
            }
        }
        if !ready.is_empty() {
            // 账号列表只经 stdin 传给脚本：不落临时文件、不进命令行、不写日志。
            let jobs = self.pool.checkin_jobs(&ready).await;
            let results = self.run_script(&jobs).await;
            let mut seen: Vec<String> = Vec::new();
            for (id, status, granted, detail) in results {
                seen.push(id.clone());
                // claimed / already 都算成功；其余记失败，等重试。
                if matches!(status.as_str(), "claimed" | "already") {
                    self.finish_success(&id, &day, granted, &status).await;
                } else {
                    self.record_failure(&id, &day, &format!("{}：{}", status, detail)).await;
                }
            }
            for id in &ready {
                if !seen.iter().any(|s| s == id) {
                    self.record_failure(id, &day, "脚本未返回该账号的结果").await;
                }
            }
        }
        self.running.store(false, Ordering::SeqCst);
        // 跑完刷新积分，面板立即更新。
        let results = self.pool.refresh_points().await;
        let ok = results.iter().filter(|r| r.get("error").is_none()).count();
        logx::info(&format!("[Checkin] 签到结束，已刷新积分：成功 {}/{} 个账号", ok, results.len()));
    }

    /// 运行签到脚本：账号列表写 stdin，逐行读 stdout 的 `XHX_RESULT`；stderr 同步读入日志
    /// （否则管道写满会把脚本卡死）。整体超过 timeout_seconds 则杀掉子进程。
    ///
    /// 返回 `(账号 id, status, granted, detail)`；脚本起不来或异常退出且没有任何结果时，
    /// 每个账号补一条失败。
    async fn run_script(&self, jobs: &[Value]) -> Vec<(String, String, i64, String)> {
        let ids: Vec<String> = jobs
            .iter()
            .filter_map(|j| j.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .collect();
        let fail_all = |msg: String| -> Vec<(String, String, i64, String)> {
            logx::warn(&format!("[Checkin] {}", msg));
            ids.iter().map(|id| (id.clone(), "error".into(), 0, msg.clone())).collect()
        };
        // 脚本路径可能是相对路径：按 workdir / 当前目录 / exe 同级与上级目录依次回退，
        // 避免直接运行 bin\xhx2api-rs.exe 时找不到 scripts\claim_daily.py。
        let script_path = resolve_script_path(&self.script, &self.workdir);
        if script_path != self.script {
            logx::info(&format!(
                "[Checkin] 签到脚本路径回退：{} → {}",
                self.script, script_path
            ));
        }
        let mut cmd = Command::new(&self.python);
        cmd.arg(&script_path)
            .arg("--stdin")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if !self.chrome_path.is_empty() {
            cmd.arg("--chrome-path").arg(&self.chrome_path);
        }
        if !self.user_agent.is_empty() {
            cmd.arg("--user-agent").arg(&self.user_agent);
        }
        if !self.workdir.is_empty() {
            cmd.current_dir(&self.workdir);
        }
        let payload = serde_json::to_string(jobs).unwrap_or_else(|_| "[]".into());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return fail_all(format!("无法启动签到脚本（{} {}）：{}", self.python, self.script, e)),
        };
        let mut stdin = child.stdin.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        // stdin：写完账号列表即关闭，脚本读到 EOF 开始处理。
        let writer = tokio::spawn(async move {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        let err_reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logx::info(&format!("[Checkin] 脚本：{}", line));
            }
        });
        let mut out: Vec<(String, String, i64, String)> = Vec::new();
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_secs(self.timeout_seconds.max(1));
        let mut timed_out = false;
        {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                let line = match tokio::time::timeout_at(deadline, lines.next_line()).await {
                    Ok(Ok(Some(l))) => l,
                    Ok(Ok(None)) | Ok(Err(_)) => break,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                };
                if let Some(rest) = line.trim().strip_prefix("XHX_RESULT ") {
                    if let Ok(v) = serde_json::from_str::<Value>(rest) {
                        out.push((
                            v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            v.get("status").and_then(|x| x.as_str()).unwrap_or("error").to_string(),
                            v.get("granted").and_then(|x| x.as_i64()).unwrap_or(0),
                            v.get("detail").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        ));
                    }
                }
            }
        }
        if timed_out {
            logx::warn(&format!("[Checkin] 签到脚本超过 {} 秒未结束，已终止", self.timeout_seconds));
            let _ = child.kill().await;
        }
        let status = child.wait().await.ok();
        let _ = writer.await;
        let _ = err_reader.await;
        // 退出码：0 全部成功、1 有失败、2 环境问题。异常退出且没有任何结果行时补失败。
        let code = status.and_then(|s| s.code()).unwrap_or(-1);
        if timed_out || (code != 0 && out.is_empty()) {
            let done: Vec<String> = out.iter().map(|r| r.0.clone()).collect();
            let msg = if timed_out {
                format!("签到脚本超过 {} 秒未结束", self.timeout_seconds)
            } else {
                format!("签到脚本异常退出（exit={}），没有返回结果", code)
            };
            logx::warn(&format!("[Checkin] {}", msg));
            out.extend(
                ids.iter()
                    .filter(|id| !done.contains(id))
                    .map(|id| (id.clone(), "error".into(), 0, msg.clone())),
            );
        }
        out
    }

    async fn finish_success(&self, id: &str, day: &str, granted: i64, status: &str) {
        let msg = if status == "already" {
            "今日积分此前已领取".to_string()
        } else {
            format!("今日积分 +{}", granted)
        };
        {
            let mut st = self.state.lock().await;
            let s = st.accounts.entry(id.to_string()).or_default();
            s.last_date = day.to_string();
            s.last_success_at = now_ms();
            s.last_msg = msg.clone();
            s.last_error = String::new();
            s.history.push(HistoryEntry {
                date: day.to_string(),
                success: true,
                points: granted,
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
        logx::info(&format!("[Checkin] 账号 {} {}", mask_id(id), msg));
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
        logx::warn(&format!("[Checkin] 账号 {} 签到失败：{}", mask_id(id), reason));
    }

    /// 后台调度循环。
    pub async fn run(self: Arc<Self>) {
        if !self.enabled {
            return;
        }
        logx::info(&format!(
            "[Checkin] 已启用：每日 {} 执行，on_start={}，脚本={} {}",
            self.time, self.on_start, self.python, self.script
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
                "id": pv.id_label,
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}
