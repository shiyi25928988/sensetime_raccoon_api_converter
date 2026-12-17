use crate::account::{mask_id, mask_phone, Account, AccountView};
use crate::logx;
use crate::sessions::{hash_for_log, Sessions};
use crate::upstream::{LoginError, Upstream};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

/// RFC3339 时间戳（本地时区）。
fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 账号池：支持导入多份认证 JSON / JSONL、会话粘性分配、token 密码重登、冷却与轮询。
pub struct Pool {
    inner: RwLock<Inner>,
    /// 每账号一把重登锁：并发重登收敛成一次真实请求（单飞）。
    refresh_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// 密码登录被拒后的退避截止时间（进程内状态）
    login_backoff: Mutex<HashMap<String, i64>>,
    file: PathBuf,
    dir: PathBuf,
    sessions: Arc<Sessions>,
    pool_exclude_ids: Vec<String>,
    relogin_margin_ms: i64,
    login_backoff_ms: i64,
    cooldown_ms: i64,
    max_attempts: usize,
    /// 首次使用某账号前先向上游只读校验一次 token
    verify_token: bool,
    /// 已校验过的账号（进程内缓存）
    verified_ids: Mutex<HashSet<String>>,
    upstream: Arc<Upstream>,
}

struct Inner {
    accounts: Vec<Account>,
    /// 无 session id 请求的轮询游标
    rr: u64,
}

impl Pool {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        file: PathBuf,
        dir: PathBuf,
        sessions: Arc<Sessions>,
        pool_exclude_ids: Vec<String>,
        relogin_margin_seconds: u64,
        login_backoff_seconds: u64,
        cooldown_seconds: u64,
        max_attempts: u64,
        verify_token: bool,
        upstream: Arc<Upstream>,
    ) -> Arc<Pool> {
        let pool = Arc::new(Pool {
            inner: RwLock::new(Inner { accounts: Vec::new(), rr: 0 }),
            refresh_locks: Mutex::new(HashMap::new()),
            login_backoff: Mutex::new(HashMap::new()),
            file,
            dir,
            sessions,
            pool_exclude_ids,
            relogin_margin_ms: (relogin_margin_seconds as i64) * 1000,
            login_backoff_ms: (login_backoff_seconds as i64) * 1000,
            cooldown_ms: (cooldown_seconds as i64) * 1000,
            max_attempts: if max_attempts == 0 { 3 } else { max_attempts as usize },
            verify_token,
            verified_ids: Mutex::new(HashSet::new()),
            upstream,
        });
        pool.load().await;
        pool
    }

    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// 签到脚本用的账号清单（含 token 与手机号：只经 stdin 传给子进程，不得落日志）。
    pub async fn checkin_jobs(&self, ids: &[String]) -> Vec<Value> {
        let inner = self.inner.read().await;
        inner
            .accounts
            .iter()
            .filter(|a| ids.iter().any(|id| id == &a.id))
            .map(|a| {
                json!({
                    "id": a.id,
                    "phone": a.phone,
                    "access_token": a.access_token,
                    "refresh_token": a.refresh_token,
                })
            })
            .collect()
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// 从 pool 文件加载；文件不存在则空池启动。
    async fn load(&self) {
        let data = match std::fs::read_to_string(&self.file) {
            Ok(d) => d,
            Err(_) => return,
        };
        let v: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(e) => {
                logx::warn(&format!("[pool] 警告：解析账号文件失败：{}", e));
                return;
            }
        };
        let mut accounts = Vec::new();
        if let Some(list) = v.get("accounts").and_then(|a| a.as_array()) {
            for item in list {
                accounts.push(Account::from_json(item));
            }
        }
        self.inner.write().await.accounts = accounts;
    }

    /// 原子回写 pool 文件（临时文件 + rename，保留未知字段）。
    pub async fn persist(&self) -> Result<()> {
        let payload = {
            let inner = self.inner.read().await;
            let mut m = serde_json::Map::new();
            m.insert(
                "accounts".into(),
                Value::Array(inner.accounts.iter().map(|a| a.to_json()).collect()),
            );
            Value::Object(m)
        };
        let mut data = serde_json::to_string_pretty(&payload)?;
        data.push('\n');
        if let Some(parent) = self.file.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, data.as_bytes())?;
        // Windows 下 rename 不能覆盖已存在文件：先删再改名。
        if std::fs::rename(&tmp, &self.file).is_err() {
            let _ = std::fs::remove_file(&self.file);
            std::fs::rename(&tmp, &self.file)?;
        }
        Ok(())
    }

    /// 把上游余额合并进账号的积分快照（保留 tasks、signed_today 等原有字段）。
    pub async fn update_points(&self, id: &str, balance: &crate::upstream::Balance) -> bool {
        let mut inner = self.inner.write().await;
        let Some(a) = inner.accounts.iter_mut().find(|a| a.id == id) else {
            return false;
        };
        let mut p = a.points.clone().unwrap_or_else(|| json!({}));
        if !p.is_object() {
            p = json!({});
        }
        p["available_points"] = json!(balance.available_points);
        p["available"] = json!(balance.available_points);
        p["daily"] = json!(balance.daily_points);
        p["monthly"] = json!(balance.monthly_points);
        p["reward"] = json!(balance.reward_points);
        p["topup"] = json!(balance.topup_points);
        p["checked_at"] = json!(now_rfc3339());
        a.points = Some(p);
        true
    }

    /// 刷新所有账号的积分：只读上游余额接口，结果合并回账号池并落盘。
    ///
    /// 多个账号并发拉取，避免账号多时按钮等太久。
    /// 返回每个账号的结果（余额明细或错误原因）。
    pub async fn refresh_points(self: &Arc<Self>) -> Vec<Value> {
        let accounts: Vec<Account> = self.inner.read().await.accounts.clone();
        let mut tasks = Vec::new();
        for a in accounts {
            let this = self.clone();
            tasks.push(tokio::spawn(async move {
                let (entry, updated) = this.refresh_one_points(&a).await;
                (entry, updated)
            }));
        }
        let mut out: Vec<Value> = Vec::new();
        let mut changed = false;
        for t in tasks {
            match t.await {
                Ok((entry, updated)) => {
                    changed = changed || updated;
                    out.push(entry);
                }
                Err(e) => logx::warn(&format!("[pool] 警告：刷新积分任务异常：{}", e)),
            }
        }
        // 按账号 id 排序，面板展示顺序稳定
        out.sort_by_key(|e| {
            e.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });
        if changed {
            if let Err(e) = self.persist().await {
                logx::warn(&format!("[pool] 警告：写回积分失败：{}", e));
            }
        }
        out
    }

    /// 刷新单个账号的积分，返回（结果 JSON，是否更新了快照）。
    async fn refresh_one_points(&self, a: &Account) -> (Value, bool) {
        let mut entry = json!({
            "id": a.id,
            "name": a.name,
            "phone": a.phone,
        });
        // 用池里的 token（临期会自动刷新），拿不到就跳过这个账号。
        let token = match self.token(&a.id, false).await {
            Ok(t) if !t.is_empty() => t,
            Ok(_) => {
                entry["error"] = json!("账号没有可用 token");
                return (entry, false);
            }
            Err(e) => {
                entry["error"] = json!(e.to_string());
                return (entry, false);
            }
        };
        match self.upstream.balance(&token).await {
            Ok(b) => {
                self.update_points(&a.id, &b).await;
                entry["available_points"] = json!(b.available_points);
                entry["wallets"] = json!({
                    "daily_points": b.daily_points,
                    "monthly_points": b.monthly_points,
                    "reward_points": b.reward_points,
                    "topup_points": b.topup_points,
                });
                (entry, true)
            }
            Err(e) => {
                entry["error"] = json!(e.to_string());
                (entry, false)
            }
        }
    }

    /// 扫描目录里的 *.json 认证配置并合并进池（启动时 + 手动重扫）。
    pub async fn scan_dir(&self) -> Result<usize> {
        let dir = self.dir.clone();
        let mut merged = 0usize;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                logx::warn(&format!("[pool] 警告：扫描目录失败（{}）：{}", dir.display(), e));
                return Ok(0);
            }
        };
        let mut names: Vec<String> = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let name = p.file_name().and_then(|x| x.to_str()).unwrap_or("").to_string();
            if name.starts_with('.') || name.ends_with(".tmp") {
                continue;
            }
            names.push(name);
        }
        names.sort();
        for name in names {
            let p = self.dir.join(&name);
            let content = match std::fs::read_to_string(&p) {
                Ok(c) => c,
                Err(e) => {
                    logx::warn(&format!("[pool] 警告：读取 {} 失败：{}", name, e));
                    continue;
                }
            };
            match Account::parse_import(&content, &name) {
                Ok(accs) => {
                    for a in accs {
                        self.merge_account(a).await;
                        merged += 1;
                    }
                }
                Err(e) => logx::warn(&format!("[pool] 警告：解析 {} 失败：{}", name, e)),
            }
        }
        if merged > 0 {
            if let Err(e) = self.persist().await {
                logx::warn(&format!("[pool] 警告：回写账号文件失败：{}", e));
            }
            logx::info(&format!(
                "[pool] 已从目录导入 {} 个账号（{}）",
                merged,
                dir.display()
            ));
        }
        Ok(merged)
    }

    /// 合并一个账号：同 id 则更新凭证，否则新增。
    async fn merge_account(&self, mut acc: Account) {
        let mut inner = self.inner.write().await;
        if let Some(existing) = inner.accounts.iter_mut().find(|a| a.id == acc.id) {
            if !acc.access_token.is_empty() {
                existing.access_token = acc.access_token.clone();
            }
            if !acc.refresh_token.is_empty() {
                existing.refresh_token = acc.refresh_token;
            }
            if !acc.phone.is_empty() {
                existing.phone = acc.phone.clone();
            }
            if !acc.user_id.is_empty() {
                existing.user_id = acc.user_id.clone();
            }
            if !acc.password.is_empty() {
                existing.password = acc.password.clone();
            }
            if !acc.access_token.is_empty() {
                existing.expires_at = acc.expires_at;
            } else {
                // 只有手机号 + 密码：token 由首次重登获得
                existing.expires_at = 0;
            }
            existing.points = acc.points.clone();
            existing.source = acc.source.clone();
            existing.last_error = String::new();
            for (k, v) in acc.extra {
                existing.extra.insert(k, v);
            }
            return;
        }
        let priority = inner.accounts.len() as i64 * 10 + 100;
        acc.priority = priority;
        inner.accounts.push(acc);
    }

    /// 导入一批账号（手动上传的 JSON）。
    pub async fn import(&self, accs: Vec<Account>) -> Result<(usize, usize)> {
        if accs.is_empty() {
            return Err(anyhow!("没有解析到任何账号"));
        }
        let mut added = 0usize;
        let mut updated = 0usize;
        for a in accs {
            let id = a.id.clone();
            let existed = {
                let inner = self.inner.read().await;
                inner.accounts.iter().any(|x| x.id == id)
            };
            self.merge_account(a).await;
            if existed {
                updated += 1;
            } else {
                added += 1;
            }
        }
        self.persist().await?;
        Ok((added, updated))
    }

    /// 账号是否在轮转池内：启用 + 池内标记 + 不在 pool_exclude_ids 里。
    pub fn in_pool(&self, a: &Account) -> bool {
        a.enabled && a.in_pool && !self.pool_exclude_ids.iter().any(|x| x == &a.id)
    }

    /// 池内可派发：在池内、未冷却、不在重登退避期；
    /// token 为空但有手机号 + 密码的也算（token() 会去重登）。
    fn usable(&self, a: &Account, now: i64, backoff: &HashMap<String, i64>) -> bool {
        self.in_pool(a)
            && a.cooldown_until <= now
            && backoff.get(&a.id).copied().unwrap_or(0) <= now
            && (!a.access_token.is_empty() || Self::can_login(a))
    }

    fn can_login(a: &Account) -> bool {
        !a.phone.is_empty() && !a.password.is_empty()
    }

    /// 可用账号快照。
    pub async fn views(&self) -> Vec<AccountView> {
        let accounts = self.inner.read().await.accounts.clone();
        let counts = self.sessions.load_counts();
        let now = Self::now_ms();
        accounts
            .iter()
            .map(|a| {
                let mut expires_in = 0i64;
                let mut expired = false;
                if a.expires_at > 0 {
                    expires_in = (a.expires_at - now) / 1000;
                    expired = a.expires_at <= now;
                }
                AccountView {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    phone: a.phone.clone(),
                    user_id: a.user_id.clone(),
                    enabled: a.enabled,
                    priority: a.priority,
                    token_tail: crate::jwt::tail(&a.access_token),
                    expires_at: a.expires_at,
                    expires_in_seconds: expires_in,
                    expired,
                    cooldown_until: a.cooldown_until,
                    last_refresh_at: a.last_refresh_at,
                    last_error: a.last_error.clone(),
                    has_refresh_token: !a.refresh_token.is_empty(),
                    source: a.source.clone(),
                    points: a.points.clone(),
                    in_pool_effective: self.in_pool(a),
                    has_password: !a.password.is_empty(),
                    sessions: counts.get(&a.id).copied().unwrap_or(0),
                    id_label: mask_id(&a.id),
                }
            })
            .collect()
    }

    pub async fn counts(&self) -> (usize, usize, usize, usize) {
        let inner = self.inner.read().await;
        let now = Self::now_ms();
        let mut total = 0;
        let mut enabled = 0;
        let mut available = 0;
        let mut cooldown = 0;
        for a in &inner.accounts {
            total += 1;
            if !a.enabled {
                continue;
            }
            enabled += 1;
            if a.cooldown_until > now {
                cooldown += 1;
                continue;
            }
            if !a.access_token.is_empty() || Self::can_login(a) {
                available += 1;
            }
        }
        (total, enabled, available, cooldown)
    }

    /// 选一个账号（hub 语义）。
    ///
    /// - `session_id` 为空：池内可用账号纯轮询，不建映射、不计数。
    /// - 有 session id：在同一把锁内「查映射 → 命中且可用（且不在 exclude 里）则返回 →
    ///   否则按池顺序取绑定最少的可用账号 → 写入映射」。
    pub async fn pick_for_session(
        &self,
        session_id: Option<&str>,
        exclude: &HashMap<String, bool>,
    ) -> Option<Account> {
        let now = Self::now_ms();
        let backoff = self.login_backoff.lock().await;
        let Some(sid) = session_id else {
            let mut inner = self.inner.write().await;
            let available: Vec<usize> = inner
                .accounts
                .iter()
                .enumerate()
                .filter(|(_, a)| self.usable(a, now, &backoff) && !exclude.contains_key(&a.id))
                .map(|(i, _)| i)
                .collect();
            if available.is_empty() {
                return None;
            }
            let idx = (inner.rr % available.len() as u64) as usize;
            inner.rr = inner.rr.wrapping_add(1);
            return Some(inner.accounts[available[idx]].clone());
        };

        let _pick = self.sessions.pick_lock().lock().await;
        let (accounts, bound) = {
            let inner = self.inner.read().await;
            (inner.accounts.clone(), self.sessions.get(sid))
        };
        // 映射有效但账号不可用（被禁用 / 移出池 / 冷却 / 退避 / 本次已试过）：解绑后重新分配。
        let hit = bound.as_ref().and_then(|id| accounts.iter().find(|a| &a.id == id));
        if let Some(a) = hit {
            if self.usable(a, now, &backoff) && !exclude.contains_key(&a.id) {
                return Some(a.clone());
            }
            logx::debug(&format!(
                "[pool] 会话 {} 原绑定账号 {} 不可用，重新分配",
                hash_for_log(sid),
                mask_id(&a.id)
            ));
        }
        let counts = self.sessions.load_counts();
        let chosen = accounts
            .iter()
            .filter(|a| self.usable(a, now, &backoff) && !exclude.contains_key(&a.id))
            .map(|a| (a, counts.get(&a.id).copied().unwrap_or(0)))
            // 绑定数最少者优先；并列取池顺序靠前的（min_by_key 稳定）
            .min_by_key(|(_, n)| *n)
            .map(|(a, _)| a.clone());
        if let Some(a) = &chosen {
            self.sessions.bind(sid, &a.id);
            logx::info(&format!(
                "[pool] 会话 {} 绑定账号 {}",
                hash_for_log(sid),
                mask_id(&a.id)
            ));
        }
        chosen
    }

    /// 当前实际会用到的账号的 token（只读操作用，比如拉模型目录）：
    /// 取第一个启用且带 token 的账号。
    pub async fn active_token(&self) -> String {
        let inner = self.inner.read().await;
        inner
            .accounts
            .iter()
            .find(|a| a.enabled && !a.access_token.is_empty())
            .map(|a| a.access_token.clone())
            .unwrap_or_default()
    }

    /// 某账号当前 token（不刷新）。
    pub async fn token_for(&self, id: &str) -> String {
        let inner = self.inner.read().await;
        inner
            .accounts
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.access_token.clone())
            .unwrap_or_default()
    }

    /// token 是否需要重登：为空 / 解析不出 exp / 剩余不足 relogin_margin。
    fn needs_relogin(&self, access_token: &str, expires_at: i64, now: i64) -> bool {
        access_token.is_empty() || expires_at <= 0 || now + self.relogin_margin_ms >= expires_at
    }

    /// 取账号可用 access_token；为空、临期或 force 时先用手机号 + 密码重登。
    pub async fn token(&self, id: &str, force: bool) -> Result<String> {
        let (token, expires_at, can_login) = {
            let inner = self.inner.read().await;
            let a = inner
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| anyhow!("账号 {} 不存在", mask_id(id)))?;
            (a.access_token.clone(), a.expires_at, Self::can_login(a))
        };
        let mut need = force || self.needs_relogin(&token, expires_at, Self::now_ms());
        // verify_token：进程内每个账号首次使用前向上游只读校验一次；
        // 校验不过就当作 token 已失效，走重登流程。
        if !need && self.verify_token && !token.is_empty() && !self.is_verified(id).await {
            match self.upstream.catalog_probe(&token).await {
                Ok(_) => self.mark_verified(id).await,
                Err(e) => {
                    logx::warn(&format!("[pool] 账号 {} 的 token 校验失败：{}", mask_id(id), e));
                    need = true;
                }
            }
        }
        if !need {
            return Ok(token);
        }
        if !can_login {
            let msg = format!("账号 {} 的 token 不可用，且没有手机号 + 密码无法重登", mask_id(id));
            self.mark_error(id, &msg).await;
            return Err(anyhow!("{}", msg));
        }
        // 单飞：拿到该账号的重登锁后重新判断，可能已被别人重登过。
        let lock = {
            let mut locks = self.refresh_locks.lock().await;
            locks
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let (token, expires_at, phone, password) = {
            let inner = self.inner.read().await;
            let a = inner
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| anyhow!("账号 {} 不存在", mask_id(id)))?;
            (
                a.access_token.clone(),
                a.expires_at,
                a.phone.clone(),
                a.password.clone(),
            )
        };
        if !force && !self.needs_relogin(&token, expires_at, Self::now_ms()) {
            self.mark_verified(id).await;
            return Ok(token);
        }
        // 被拒后的退避期内不再尝试（force 可越过，比如 401 后的重试）。
        if !force && self.login_backoff.lock().await.get(id).copied().unwrap_or(0) > Self::now_ms() {
            let msg = format!("账号 {} 处于重登退避期", mask_id(id));
            return Err(anyhow!("{}", msg));
        }
        let access = match self.relogin(id, &phone, &password).await {
            Ok(t) => t,
            Err(e) => return Err(anyhow!("{}", e)),
        };
        self.mark_verified(id).await;
        Ok(access)
    }

    /// 用手机号 + 密码重登并回写账号。被拒 → 记 last_error 并退避；暂时性错误不改状态。
    async fn relogin(&self, id: &str, phone: &str, password: &str) -> Result<String, String> {
        logx::info(&format!("[pool] 账号 {}（{}）密码重登", mask_id(id), mask_phone(phone)));
        match self.upstream.login_with_password(phone, password).await {
            Ok((access, refresh)) => {
                {
                    let mut inner = self.inner.write().await;
                    if let Some(a) = inner.accounts.iter_mut().find(|a| a.id == id) {
                        a.access_token = access.clone();
                        if !refresh.is_empty() {
                            a.refresh_token = refresh;
                        }
                        a.expires_at = crate::jwt::expiry_ms(&access);
                        a.last_refresh_at = Self::now_ms();
                        a.last_error = String::new();
                    }
                }
                self.login_backoff.lock().await.remove(id);
                if let Err(e) = self.persist().await {
                    logx::warn(&format!("[pool] 警告：回写账号文件失败：{}", e));
                }
                logx::info(&format!("[pool] 账号 {}（{}）重登成功", mask_id(id), mask_phone(phone)));
                Ok(access)
            }
            Err(LoginError::Rejected(msg)) => {
                let full = format!("密码重登被拒：{}", msg);
                self.mark_error(id, &full).await;
                let until = Self::now_ms() + self.login_backoff_ms;
                self.login_backoff.lock().await.insert(id.to_string(), until);
                logx::warn(&format!(
                    "[pool] 账号 {}（{}）{}，{} 秒内不再重登",
                    mask_id(id),
                    mask_phone(phone),
                    full,
                    self.login_backoff_ms / 1000
                ));
                Err(full)
            }
            Err(LoginError::Transient(msg)) => {
                // 暂时性故障：不改账号状态，下次再用时重试。
                logx::warn(&format!(
                    "[pool] 账号 {}（{}）重登暂时失败：{}",
                    mask_id(id),
                    mask_phone(phone),
                    msg
                ));
                Err(format!("密码重登暂时失败：{}", msg))
            }
        }
    }

    /// 维护任务：对所有账号（含池外）token 剩余 ≤ margin 的执行密码重登（遵守退避）。
    /// 返回重登成功的账号数。
    pub async fn relogin_expiring(self: &Arc<Self>, margin_ms: i64) -> usize {
        let ids: Vec<String> = {
            let inner = self.inner.read().await;
            let now = Self::now_ms();
            inner
                .accounts
                .iter()
                .filter(|a| {
                    Self::can_login(a) && (a.access_token.is_empty() || a.expires_at <= now + margin_ms)
                })
                .map(|a| a.id.clone())
                .collect()
        };
        let mut ok = 0;
        for id in ids {
            if self.token(&id, false).await.is_ok() {
                ok += 1;
            }
        }
        ok
    }

    /// 该账号是否已在本次运行中校验过。
    async fn is_verified(&self, id: &str) -> bool {
        self.verified_ids.lock().await.contains(id)
    }

    async fn mark_verified(&self, id: &str) {
        self.verified_ids.lock().await.insert(id.to_string());
    }

    pub async fn cooldown(&self, id: &str) {
        {
            let mut inner = self.inner.write().await;
            if let Some(a) = inner.accounts.iter_mut().find(|a| a.id == id) {
                a.cooldown_until = Self::now_ms() + self.cooldown_ms;
                a.last_error = "上游返回 429，账号已冷却".into();
            }
        }
        let _ = self.persist().await;
    }

    pub async fn mark_error(&self, id: &str, message: &str) {
        {
            let mut inner = self.inner.write().await;
            if let Some(a) = inner.accounts.iter_mut().find(|a| a.id == id) {
                a.last_error = message.to_string();
            }
        }
        let _ = self.persist().await;
    }

    /// 更新账号（只改给出的字段）。
    pub async fn update(&self, id: &str, patch: Value) -> Result<()> {
        {
            let mut inner = self.inner.write().await;
            let obj = patch.as_object().ok_or_else(|| anyhow!("请求体必须是 JSON 对象"))?;
            let found = inner.accounts.iter_mut().find(|a| a.id == id);
            let a = match found {
                Some(a) => a,
                None => return Err(anyhow!("账号 {} 不存在", mask_id(id))),
            };
            for (k, v) in obj {
                match k.as_str() {
                    "name" => {
                        if let Some(s) = v.as_str() {
                            a.name = s.to_string();
                        }
                    }
                    "phone" => {
                        if let Some(s) = v.as_str() {
                            a.phone = s.to_string();
                        }
                    }
                    "priority" => {
                        if let Some(n) = v.as_i64() {
                            a.priority = n;
                        }
                    }
                    "enabled" => {
                        if let Some(b) = v.as_bool() {
                            a.enabled = b;
                        }
                    }
                    "access_token" => {
                        if let Some(s) = v.as_str() {
                            a.access_token = s.trim().to_string();
                            a.expires_at = crate::jwt::expiry_ms(&a.access_token);
                            a.user_id = crate::jwt::user_id(&a.access_token);
                        }
                    }
                    "refresh_token" => {
                        if let Some(s) = v.as_str() {
                            a.refresh_token = s.trim().to_string();
                        }
                    }
                    "in_pool" => {
                        if let Some(b) = v.as_bool() {
                            a.in_pool = b;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.persist().await
    }

    /// 删除账号。
    pub async fn remove(&self, id: &str) -> Result<()> {
        {
            let mut inner = self.inner.write().await;
            let before = inner.accounts.len();
            inner.accounts.retain(|a| a.id != id);
            if inner.accounts.len() == before {
                return Err(anyhow!("账号 {} 不存在", mask_id(id)));
            }
        }
        self.persist().await
    }

    /// 用某账号当前 token 只读打一次上游目录（测试用）。
    pub async fn test_token(&self, id: &str) -> Result<(u16, usize)> {
        let token = {
            let inner = self.inner.read().await;
            let a = inner
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| anyhow!("账号 {} 不存在", mask_id(id)))?;
            a.access_token.clone()
        };
        if token.is_empty() {
            return Err(anyhow!("账号没有可用 token"));
        }
        self.upstream.catalog_probe(&token).await
    }
}
