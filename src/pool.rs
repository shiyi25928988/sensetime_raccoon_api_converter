use crate::account::{Account, AccountView};
use crate::logx;
use crate::upstream::Upstream;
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

/// 账号池：支持导入多份认证 JSON、手动切换选中账号、token 自动刷新、冷却与轮转。
pub struct Pool {
    inner: RwLock<Inner>,
    /// 每账号一把刷新锁：并发刷新收敛成一次真实请求（单飞）。
    refresh_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    file: PathBuf,
    active_file: PathBuf,
    dir: PathBuf,
    strategy: String,
    refresh_margin_ms: i64,
    cooldown_ms: i64,
    max_attempts: usize,
    refresh_on_401: bool,
    /// 首次使用某账号前先向上游只读校验一次 token
    verify_token: bool,
    /// 已校验过的账号（进程内缓存）
    verified_ids: Mutex<HashSet<String>>,
    upstream: Arc<Upstream>,
}

struct Inner {
    accounts: Vec<Account>,
    /// 手动切换选中的账号 id
    selected: Option<String>,
    rr: u64,
}

impl Pool {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        file: PathBuf,
        active_file: PathBuf,
        dir: PathBuf,
        strategy: String,
        refresh_margin_seconds: u64,
        cooldown_seconds: u64,
        max_attempts: u64,
        refresh_on_401: bool,
        verify_token: bool,
        upstream: Arc<Upstream>,
    ) -> Arc<Pool> {
        let pool = Arc::new(Pool {
            inner: RwLock::new(Inner { accounts: Vec::new(), selected: None, rr: 0 }),
            refresh_locks: Mutex::new(HashMap::new()),
            file,
            active_file,
            dir,
            strategy,
            refresh_margin_ms: (refresh_margin_seconds as i64) * 1000,
            cooldown_ms: (cooldown_seconds as i64) * 1000,
            max_attempts: if max_attempts == 0 { 3 } else { max_attempts as usize },
            refresh_on_401,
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

    pub fn refresh_on_401(&self) -> bool {
        self.refresh_on_401
    }

    pub fn strategy(&self) -> &str {
        &self.strategy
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
        // 手动选中的账号单独存放在 active_file。
        let selected = std::fs::read_to_string(&self.active_file)
            .ok()
            .and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .and_then(|v| v.get("selected").and_then(|s| s.as_str()).map(|s| s.to_string()));
        let mut inner = self.inner.write().await;
        inner.accounts = accounts;
        inner.selected = selected.filter(|s| inner.accounts.iter().any(|a| &a.id == s));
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
        self.persist_selection().await
    }

    /// 单独保存「手动选中的账号」。
    async fn persist_selection(&self) -> Result<()> {
        let selected = self.inner.read().await.selected.clone();
        let payload = match selected {
            Some(s) => json!({ "selected": s }),
            None => json!({ "selected": Value::Null }),
        };
        if let Some(parent) = self.active_file.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = self.active_file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&payload)?.as_bytes())?;
        if std::fs::rename(&tmp, &self.active_file).is_err() {
            let _ = std::fs::remove_file(&self.active_file);
            std::fs::rename(&tmp, &self.active_file)?;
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
    async fn merge_account(&self, acc: Account) {
        let mut inner = self.inner.write().await;
        if let Some(existing) = inner.accounts.iter_mut().find(|a| a.id == acc.id) {
            existing.access_token = acc.access_token;
            if !acc.refresh_token.is_empty() {
                existing.refresh_token = acc.refresh_token;
            }
            if !acc.phone.is_empty() {
                existing.phone = acc.phone.clone();
            }
            if !acc.user_id.is_empty() {
                existing.user_id = acc.user_id.clone();
            }
            existing.expires_at = acc.expires_at;
            existing.points = acc.points.clone();
            existing.source = acc.source.clone();
            existing.last_error = String::new();
            for (k, v) in acc.extra {
                existing.extra.insert(k, v);
            }
            return;
        }
        let priority = inner.accounts.len() as i64 * 10 + 100;
        let mut acc = acc;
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

    /// 手动切换：选中某个账号（strategy=manual 时只用它）。
    pub async fn select(&self, id: &str) -> Result<()> {
        {
            let mut inner = self.inner.write().await;
            if !inner.accounts.iter().any(|a| a.id == id) {
                return Err(anyhow!("账号 {} 不存在", id));
            }
            inner.selected = Some(id.to_string());
        }
        self.persist_selection().await?;
        logx::info(&format!("[pool] 已手动切换到账号 {}", id));
        Ok(())
    }

    /// 取消选中（回到自动轮转）。
    pub async fn clear_selection(&self) -> Result<()> {
        {
            let mut inner = self.inner.write().await;
            inner.selected = None;
        }
        self.persist_selection().await?;
        logx::info("[pool] 已取消手动切换，回到自动选号");
        Ok(())
    }

    pub async fn selected(&self) -> Option<String> {
        self.inner.read().await.selected.clone()
    }

    /// 可用账号快照。
    pub async fn views(&self) -> Vec<AccountView> {
        let (accounts, sel) = {
            let inner = self.inner.read().await;
            (inner.accounts.clone(), inner.selected.clone())
        };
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
                    active: sel.as_deref() == Some(a.id.as_str()),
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
            if !a.access_token.is_empty() {
                available += 1;
            }
        }
        (total, enabled, available, cooldown)
    }

    /// 选一个可用账号。
    ///
    /// strategy=manual：优先使用手动选中的账号；选中账号不可用（禁用/冷却/无 token）时
    /// 回退到其它可用账号（保证服务不中断）。
    pub async fn pick(&self, exclude: &HashMap<String, bool>) -> Option<Account> {
        let mut inner = self.inner.write().await;
        let now = Self::now_ms();
        let eligible = |a: &Account| -> bool {
            a.enabled
                && !a.access_token.is_empty()
                && a.cooldown_until <= now
                && !exclude.get(&a.id).copied().unwrap_or(false)
        };
        if self.strategy == "manual" {
            if let Some(sid) = inner.selected.clone() {
                if let Some(a) = inner.accounts.iter().find(|a| a.id == sid) {
                    if eligible(a) {
                        return Some(a.clone());
                    }
                }
            }
        }
        let available: Vec<usize> = inner
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| eligible(a))
            .map(|(i, _)| i)
            .collect();
        if available.is_empty() {
            return None;
        }
        let chosen_idx = if self.strategy == "priority" {
            let mut best = available[0];
            for &i in &available[1..] {
                if inner.accounts[i].priority < inner.accounts[best].priority {
                    best = i;
                }
            }
            best
        } else {
            let idx = (inner.rr % available.len() as u64) as usize;
            inner.rr = inner.rr.wrapping_add(1);
            available[idx]
        };
        Some(inner.accounts[chosen_idx].clone())
    }

    /// 当前实际会用到的账号的 token（只读操作用，比如拉模型目录）。
    ///
    /// 手动切换策略下要优先用被选中的账号：账号池里排在前面那个可能已经失效，
    /// 用它的 token 拉目录会 401，模型目录就一直是空的。
    pub async fn active_token(&self) -> String {
        let inner = self.inner.read().await;
        if let Some(sel) = inner.selected.as_ref() {
            if let Some(a) = inner.accounts.iter().find(|a| &a.id == sel) {
                if a.enabled && !a.access_token.is_empty() {
                    return a.access_token.clone();
                }
            }
        }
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

    fn expiring(&self, expires_at: i64, now: i64) -> bool {
        if expires_at <= 0 {
            return false;
        }
        now + self.refresh_margin_ms >= expires_at
    }

    /// 取账号可用 access_token；临期或 force 时先刷新。
    pub async fn token(&self, id: &str, force: bool) -> Result<String> {
        let (token, refresh_token, expires_at) = {
            let inner = self.inner.read().await;
            let a = inner
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| anyhow!("账号 {} 不存在", id))?;
            (a.access_token.clone(), a.refresh_token.clone(), a.expires_at)
        };
        let mut need = force || self.expiring(expires_at, Self::now_ms());
        // verify_token：进程内每个账号首次使用前向上游只读校验一次；
        // 校验不过就当作 token 已失效，走刷新流程。
        if !need && self.verify_token && !token.is_empty() && !self.is_verified(id).await {
            match self.upstream.catalog_probe(&token).await {
                Ok(_) => self.mark_verified(id).await,
                Err(e) => {
                    logx::warn(&format!("[pool] 账号 {} 的 token 校验失败：{}", id, e));
                    need = true;
                }
            }
        }
        if !need || refresh_token.is_empty() {
            return Ok(token);
        }
        // 单飞：拿到该账号的刷新锁后重新判断，可能已被别人刷新过。
        let lock = {
            let mut locks = self.refresh_locks.lock().await;
            locks
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let (token, refresh_token, expires_at) = {
            let inner = self.inner.read().await;
            let a = inner
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| anyhow!("账号 {} 不存在", id))?;
            (a.access_token.clone(), a.refresh_token.clone(), a.expires_at)
        };
        if !force && !self.expiring(expires_at, Self::now_ms()) {
            self.mark_verified(id).await;
            return Ok(token);
        }
        let refreshed = self.upstream.refresh(&refresh_token).await;
        let (access, new_refresh) = match refreshed {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                self.mark_error(id, &msg).await;
                return Err(anyhow!("{}", msg));
            }
        };
        {
            let mut inner = self.inner.write().await;
            if let Some(a) = inner.accounts.iter_mut().find(|a| a.id == id) {
                a.access_token = access.clone();
                if !new_refresh.is_empty() {
                    a.refresh_token = new_refresh;
                }
                a.expires_at = crate::jwt::expiry_ms(&access);
                a.last_refresh_at = Self::now_ms();
                a.last_error = String::new();
            }
        }
        if let Err(e) = self.persist().await {
            logx::warn(&format!("[pool] 警告：回写账号文件失败：{}", e));
        }
        self.mark_verified(id).await;
        Ok(access)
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
                None => return Err(anyhow!("账号 {} 不存在", id)),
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
                return Err(anyhow!("账号 {} 不存在", id));
            }
            if inner.selected.as_deref() == Some(id) {
                inner.selected = None;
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
                .ok_or_else(|| anyhow!("账号 {} 不存在", id))?;
            a.access_token.clone()
        };
        if token.is_empty() {
            return Err(anyhow!("账号没有可用 token"));
        }
        self.upstream.catalog_probe(&token).await
    }
}
