use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::Path;

fn d_listen() -> String { "0.0.0.0:3066".into() }
fn d_llm_base() -> String { "https://xiaohuanxiong.com/api/web/llm/v2".into() }
fn d_auth_base() -> String { "https://xiaohuanxiong.com/api/web/auth/v1".into() }
fn d_points_base() -> String { "https://xiaohuanxiong.com/api/web/points/v1".into() }
fn d_origin() -> String { "https://xiaohuanxiong.com".into() }
fn d_strategy() -> String { "manual".into() }
fn d_dir() -> String { "./data/accounts".into() }
fn d_pool_file() -> String { "./data/accounts.json".into() }
fn d_active_file() -> String { "./data/active.json".into() }
fn d_checkin_time() -> String { "00:01".into() }
fn d_checkin_hist() -> String { "./data/checkin.json".into() }
fn d_catalog_file() -> String { "./data/model_catalog.json".into() }
fn d_true() -> bool { true }
fn d_false() -> bool { false }
fn d_u64_zero() -> u64 { 0 }
fn d_u64_10() -> u64 { 10 }
fn d_u64_30() -> u64 { 30 }
fn d_u64_120() -> u64 { 120 }
fn d_u64_300() -> u64 { 300 }
fn d_u64_600() -> u64 { 600 }
fn d_u64_20() -> u64 { 20 }
fn d_u64_25() -> u64 { 25 }
fn d_usize_500() -> usize { 500 }
fn d_default_model() -> String { "sn-glm-5-3-flash".into() }
fn d_validate() -> String { "catalog".into() }
fn d_level() -> String { "info".into() }
fn d_title() -> String { "小浣熊反代".into() }
fn d_bills_limit() -> u64 { 20 }
fn d_retry_interval() -> u64 { 30 }
fn d_max_attempts() -> u64 { 5 }
fn d_history_days() -> u64 { 30 }
fn d_max_body_mb() -> u64 { 64 }
fn d_tray_tip() -> String { "商汤小浣熊反代".into() }

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "d_listen")]
    pub listen: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub upstream: Upstream,
    #[serde(default)]
    pub accounts: Accounts,
    #[serde(default)]
    pub models: Models,
    #[serde(default)]
    pub log: Log,
    #[serde(default)]
    pub admin: Admin,
    #[serde(default)]
    pub checkin: Checkin,
    #[serde(default = "d_u64_10")]
    pub shutdown_timeout_seconds: u64,
    #[serde(default = "d_max_body_mb")]
    pub max_body_mb: u64,
    #[serde(default)]
    pub tray: Tray,
}

/// 系统托盘图标（仅 Windows 生效）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tray {
    /// 是否创建右下角托盘图标
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// 启动后自动用默认浏览器打开管理面板
    #[serde(default = "d_true")]
    pub open_browser_on_start: bool,
    /// 托盘图标悬停提示
    #[serde(default = "d_tray_tip")]
    pub tip: String,
}

impl Default for Tray {
    fn default() -> Self {
        Self {
            enabled: true,
            open_browser_on_start: true,
            tip: d_tray_tip(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    #[serde(default = "d_llm_base")]
    pub llm_base: String,
    #[serde(default = "d_auth_base")]
    pub auth_base: String,
    #[serde(default = "d_points_base")]
    pub points_base: String,
    #[serde(default = "d_origin")]
    pub origin: String,
    #[serde(default = "d_u64_30")]
    pub connect_timeout_seconds: u64,
    #[serde(default = "d_u64_120")]
    pub response_header_timeout_seconds: u64,
    #[serde(default = "d_u64_zero")]
    pub request_timeout_seconds: u64,
    #[serde(default = "d_u64_30")]
    pub refresh_timeout_seconds: u64,
    #[serde(default = "d_u64_10")]
    pub catalog_timeout_seconds: u64,
    #[serde(default = "d_u64_20")]
    pub balance_timeout_seconds: u64,
    #[serde(default = "d_u64_25")]
    pub bills_timeout_seconds: u64,
    #[serde(default = "d_false")]
    pub insecure_skip_verify: bool,
    #[serde(default = "d_true")]
    pub verify_token: bool,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

impl Default for Upstream {
    fn default() -> Self {
        Self {
            llm_base: d_llm_base(),
            auth_base: d_auth_base(),
            points_base: d_points_base(),
            origin: d_origin(),
            connect_timeout_seconds: d_u64_30(),
            response_header_timeout_seconds: d_u64_120(),
            request_timeout_seconds: d_u64_zero(),
            refresh_timeout_seconds: d_u64_30(),
            catalog_timeout_seconds: d_u64_10(),
            balance_timeout_seconds: d_u64_20(),
            bills_timeout_seconds: d_u64_25(),
            insecure_skip_verify: false,
            verify_token: true,
            user_agent: String::new(),
            extra_headers: Default::default(),
        }
    }
}

/// 账号池配置。
///
/// strategy = "manual"      手动切换：只使用面板里选中的账号（不可用时回退到其它可用账号）
/// strategy = "round_robin" 在可用账号间轮转
/// strategy = "priority"    按 priority 升序（数值越小越优先）
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accounts {
    /// 账号池状态文件（账号、token、运行期状态）
    #[serde(default = "d_pool_file")]
    pub file: String,
    /// 认证 JSON 配置文件所在目录（启动时扫描 *.json）
    #[serde(default = "d_dir")]
    pub dir: String,
    /// 手动切换状态落盘文件
    #[serde(default = "d_active_file")]
    pub active_file: String,
    #[serde(default = "d_strategy")]
    pub strategy: String,
    /// 过期前多久主动刷新 token（秒）
    #[serde(default = "d_u64_300")]
    pub refresh_margin_seconds: u64,
    /// 上游 429/5xx 后该账号冷却时长（秒）
    #[serde(default = "d_u64_600")]
    pub cooldown_seconds: u64,
    /// 一次客户端请求最多尝试几个不同账号
    #[serde(default = "d_u64_zero")]
    pub max_attempts: u64,
    /// 收到 401 时强制刷新同账号并重试一次
    #[serde(default = "d_true")]
    pub refresh_on_401: bool,
    /// 导入时自动校验 token（打一次上游模型目录）
    #[serde(default = "d_true")]
    pub verify_on_import: bool,
    /// 积分自动刷新间隔（秒，0 = 不自动刷新，只在面板手动刷新）
    #[serde(default = "d_u64_300")]
    pub points_refresh_seconds: u64,
}

impl Default for Accounts {
    fn default() -> Self {
        Self {
            file: d_pool_file(),
            dir: d_dir(),
            active_file: d_active_file(),
            strategy: d_strategy(),
            refresh_margin_seconds: d_u64_300(),
            cooldown_seconds: d_u64_600(),
            max_attempts: d_u64_zero(),
            refresh_on_401: true,
            verify_on_import: true,
            points_refresh_seconds: d_u64_300(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    #[serde(default = "d_default_model")]
    pub default: String,
    #[serde(default = "d_validate")]
    pub validate: String,
    #[serde(default = "d_u64_600")]
    pub catalog_cache_seconds: u64,
    #[serde(default = "d_catalog_file")]
    pub catalog_cache_file: String,
}

impl Default for Models {
    fn default() -> Self {
        Self {
            default: d_default_model(),
            validate: d_validate(),
            catalog_cache_seconds: d_u64_600(),
            catalog_cache_file: d_catalog_file(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    #[serde(default = "d_level")]
    pub level: String,
    #[serde(default = "d_true")]
    pub access_log: bool,
    #[serde(default = "d_usize_500")]
    pub buffer_size: usize,
    #[serde(default)]
    pub file: String,
}

impl Default for Log {
    fn default() -> Self {
        Self { level: d_level(), access_log: true, buffer_size: d_usize_500(), file: String::new() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admin {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "d_title")]
    pub title: String,
}

impl Default for Admin {
    fn default() -> Self {
        Self { enabled: true, api_key: String::new(), title: d_title() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkin {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_checkin_time")]
    pub time: String,
    #[serde(default = "d_true")]
    pub on_start: bool,
    #[serde(default = "d_true")]
    pub verify_bills: bool,
    #[serde(default = "d_bills_limit")]
    pub bills_limit: u64,
    #[serde(default = "d_retry_interval")]
    pub retry_interval_minutes: u64,
    #[serde(default = "d_max_attempts")]
    pub max_attempts_per_day: u64,
    #[serde(default = "d_checkin_hist")]
    pub history_file: String,
    #[serde(default = "d_history_days")]
    pub history_days: u64,
    /// 账号之间的串行间隔（毫秒）
    #[serde(default = "d_u64_zero")]
    pub spacing_ms: u64,
}

impl Default for Checkin {
    fn default() -> Self {
        Self {
            enabled: true,
            time: d_checkin_time(),
            on_start: true,
            verify_bills: true,
            bills_limit: d_bills_limit(),
            retry_interval_minutes: d_retry_interval(),
            max_attempts_per_day: d_max_attempts(),
            history_file: d_checkin_hist(),
            history_days: d_history_days(),
            spacing_ms: 0,
        }
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Config> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("读取配置失败：{path}"))?;
        let stripped = strip_jsonc(&raw);
        let cfg: Config = serde_json::from_str(&stripped)
            .with_context(|| format!("解析配置失败：{path}（未知键会报错）"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.listen.trim().is_empty() {
            return Err(anyhow!("listen 不能为空"));
        }
        if let Some((host, port)) = self.listen.rsplit_once(':') {
            let p: u32 = port.trim().parse().map_err(|_| anyhow!("监听端口非法：{port}"))?;
            if p > 65535 {
                return Err(anyhow!("监听端口越界：{p}"));
            }
            if host.is_empty() {
                return Err(anyhow!("监听地址缺少主机名：{}", self.listen));
            }
        }
        if !matches!(self.accounts.strategy.as_str(), "manual" | "round_robin" | "priority") {
            return Err(anyhow!("accounts.strategy 非法：{}", self.accounts.strategy));
        }
        if !matches!(self.models.validate.as_str(), "none" | "catalog") {
            return Err(anyhow!("models.validate 非法：{}", self.models.validate));
        }
        if !matches!(self.log.level.as_str(), "debug" | "info" | "warn" | "error") {
            return Err(anyhow!("log.level 非法：{}", self.log.level));
        }
        if let Some(p) = Path::new(&self.accounts.dir).parent() {
            if !p.as_os_str().is_empty() {
                std::fs::create_dir_all(p).ok();
            }
        }
        Ok(())
    }
}

/// 去掉 JSONC 的注释与尾逗号（支持 `//`、`/* */`）。
pub fn strip_jsonc(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut esc = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if n == '/' {
                i += 2;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if n == '*' {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    // 去掉尾逗号
    let chars: Vec<char> = out.chars().collect();
    let mut res = String::with_capacity(out.len());
    let mut j = 0usize;
    let mut in_s = false;
    let mut e = false;
    while j < chars.len() {
        let c = chars[j];
        if in_s {
            res.push(c);
            if e {
                e = false;
            } else if c == '\\' {
                e = true;
            } else if c == '"' {
                in_s = false;
            }
            j += 1;
            continue;
        }
        if c == '"' {
            in_s = true;
            res.push(c);
            j += 1;
            continue;
        }
        if c == ',' {
            let mut k = j + 1;
            while k < chars.len() && chars[k].is_whitespace() {
                k += 1;
            }
            if k < chars.len() && (chars[k] == '}' || chars[k] == ']') {
                j += 1;
                continue;
            }
        }
        res.push(c);
        j += 1;
    }
    res
}
