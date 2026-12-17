mod account;
mod app;
mod catalog;
mod checkin;
mod config;
mod crypto;
mod jwt;
mod logbuf;
mod logx;
mod pool;
mod server;
mod sessions;
mod tray;
mod upstream;

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = parse_args();
    let cfg = match config::Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            tray::show_error(&format!("配置加载失败：{}\n\n{}", config_path, e));
            return Err(e);
        }
    };
    logx::init(&cfg.log.level, &cfg.log.file);

    let deprecated = cfg.deprecated_keys();
    if !deprecated.is_empty() {
        logx::warn(&format!(
            "[config] 以下配置项已废弃、不再生效（可从 config.json 删除）：{}",
            deprecated.join("、")
        ));
    }

    logx::info(&format!(
        "版本={} 配置={}",
        env!("CARGO_PKG_VERSION"),
        config_path
    ));

    let client = upstream::Upstream::build(
        Duration::from_secs(cfg.upstream.connect_timeout_seconds),
        cfg.upstream.insecure_skip_verify,
        &cfg.upstream.user_agent,
    )?;
    let up = Arc::new(upstream::Upstream {
        client,
        llm_base: cfg.upstream.llm_base.clone(),
        auth_base: cfg.upstream.auth_base.clone(),
        points_base: cfg.upstream.points_base.clone(),
        origin: cfg.upstream.origin.clone(),
        extra_headers: cfg.upstream.extra_headers.clone(),
        request_timeout: Duration::from_secs(cfg.upstream.request_timeout_seconds),
        header_timeout: Duration::from_secs(cfg.upstream.response_header_timeout_seconds),
        login_timeout: Duration::from_secs(cfg.upstream.login_timeout_seconds),
        catalog_timeout: Duration::from_secs(cfg.upstream.catalog_timeout_seconds),
        balance_timeout: Duration::from_secs(cfg.upstream.balance_timeout_seconds),
        bills_timeout: Duration::from_secs(cfg.upstream.bills_timeout_seconds),
    });

    let sessions = std::sync::Arc::new(sessions::Sessions::load(
        std::path::PathBuf::from(&cfg.accounts.sessions_file),
        cfg.accounts.session_ttl_seconds,
    ));
    let pool = pool::Pool::new(
        std::path::PathBuf::from(&cfg.accounts.file),
        std::path::PathBuf::from(&cfg.accounts.dir),
        sessions,
        cfg.accounts.pool_exclude_ids.clone(),
        cfg.accounts.relogin_margin_seconds,
        cfg.accounts.login_backoff_seconds,
        cfg.accounts.cooldown_seconds,
        cfg.accounts.max_attempts,
        cfg.upstream.verify_token,
        up.clone(),
    )
    .await;

    // 启动时扫描目录里的认证 JSON 配置。
    let scanned = pool.scan_dir().await.unwrap_or(0);
    let (total, enabled, available, cooldown) = pool.counts().await;

    let catalog = catalog::Catalog::new(
        cfg.models.catalog_cache_seconds,
        std::path::PathBuf::from(&cfg.models.catalog_cache_file),
        up.clone(),
    )
    .await;

    let chk = checkin::Checkin::new(
        &cfg.checkin,
        pool.clone(),
    )
    .await;

    // 运行时生效的 API Key：初值来自 config.json，面板可随时生成/关闭。
    let api_key = Arc::new(RwLock::new(cfg.api_key.clone()));
    if !cfg.api_key.is_empty() {
        logx::info("[api_key] 已启用客户端鉴权（来自 config.json）");
    } else {
        logx::info("[api_key] 未设置客户端鉴权，/v1 接口不需要 token");
    }

    let started_at_ms = app::now_ms();
    let state = app::AppState {
        cfg: Arc::new(cfg.clone()),
        api_key,
        config_path: config_path.clone(),
        pool: pool.clone(),
        upstream: up,
        catalog: catalog.clone(),
        logs: Arc::new(logbuf::LogBuffer::new(cfg.log.buffer_size, cfg.log.access_log)),
        checkin: chk.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: chrono::Local::now().to_rfc3339(),
        started_at_ms,
    };

    // 预热模型目录（有 token 时）。
    let token = pool.active_token().await;
    if !token.is_empty() {
        let cat = catalog.clone();
        tokio::spawn(async move {
            match cat.refresh(&token).await {
                Ok(n) => logx::info(&format!("[catalog] 已拉取上游模型目录：{} 条", n)),
                Err(e) => logx::warn(&format!("[catalog] 拉取失败：{}", e)),
            }
        });
    }

    // 定期刷新账号积分：面板显示的剩余积分保持接近实时。
    let points_interval = cfg.accounts.points_refresh_seconds;
    if points_interval > 0 {
        let pool2 = pool.clone();
        tokio::spawn(async move {
            loop {
                let results = pool2.refresh_points().await;
                let ok = results.iter().filter(|r| r.get("error").is_none()).count();
                logx::info(&format!(
                    "[points] 已刷新积分：成功 {}/{} 个账号（间隔 {}s）",
                    ok,
                    results.len(),
                    points_interval
                ));
                tokio::time::sleep(Duration::from_secs(points_interval)).await;
            }
        });
    }

    // 维护任务：清理过期会话映射，并给临期账号（含池外）密码重登。
    if cfg.accounts.maintenance_seconds > 0 {
        let pool2 = pool.clone();
        let interval = cfg.accounts.maintenance_seconds;
        let margin_ms = (cfg.accounts.nightly_relogin_margin_seconds as i64) * 1000;
        tokio::spawn(async move {
            loop {
                let purged = pool2.sessions().purge();
                let relogged = pool2.relogin_expiring(margin_ms).await;
                logx::info(&format!(
                    "[maint] 维护完成：清理过期会话 {} 条，临期重登成功 {} 个账号（间隔 {}s）",
                    purged, relogged, interval
                ));
                tokio::time::sleep(Duration::from_secs(interval)).await;
            }
        });
    }

    // 启动签到后台任务。
    if cfg.checkin.enabled {
        let chk2 = chk.clone();
        tokio::spawn(async move { chk2.run().await; });
    }

    let app = server::router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    let addr = listener.local_addr()?;
    logx::info(&format!(
        "生效配置：监听={} 账号={}/{} 可用={} 冷却={} 目录扫描={} 模型目录={}",
        addr,
        total,
        enabled,
        available,
        cooldown,
        scanned,
        catalog.count().await
    ));
    logx::info(&format!("管理面板：{}", panel_url(&cfg.listen)));

    // 系统托盘图标（Windows）：左键打开管理面板，右键菜单可看服务地址、开日志目录或退出服务。
    let stop_flag = Arc::new(AtomicBool::new(false));
    if cfg.tray.enabled {
        let panel = panel_url(&cfg.listen);
        let addr = display_addr(&cfg.listen);
        let log_dir = std::path::Path::new(&cfg.log.file)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string());
        let opts = tray::TrayOptions {
            panel_url: panel.clone(),
            addr: addr.clone(),
            log_dir,
            tip: cfg.tray.tip.clone(),
        };
        if tray::spawn(opts, stop_flag.clone()) {
            logx::info(&format!(
                "[tray] 托盘图标已启动（服务 {}，面板 {}）",
                addr, panel
            ));
        }
        if cfg.tray.open_browser_on_start {
            tray::open_url(&panel);
        }
    }

    // 收到退出信号后开始优雅停机，并给在途请求一个收尾窗口；
    // 超过 shutdown_timeout_seconds 仍未停机则强制退出。
    let shutdown_timeout = cfg.shutdown_timeout_seconds.max(1);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal(stop_flag).await;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(shutdown_timeout)).await;
                logx::warn(&format!(
                    "优雅关闭超过 {} 秒仍未完成，强制退出",
                    shutdown_timeout
                ));
                std::process::exit(0);
            });
        })
        .await?;
    logx::info("服务已退出");
    Ok(())
}

/// 解析命令行：--config <path> 或第一个位置参数。
fn parse_args() -> String {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                if let Some(p) = args.get(i + 1) {
                    return p.clone();
                }
            }
            "--help" | "-h" => {
                println!("用法：xhx2api-rs [--config <path>]");
                std::process::exit(0);
            }
            other if !other.starts_with('-') => return other.to_string(),
            _ => {}
        }
        i += 1;
    }
    "config.json".to_string()
}

/// 由监听地址推导管理面板地址（0.0.0.0 / [::] 归一为 127.0.0.1）。
fn panel_url(listen: &str) -> String {
    let (host, port) = split_listen(listen);
    format!("http://{}:{}/admin", host, port)
}

/// 由监听地址推导显示用的服务地址，例如 127.0.0.1:3066（托盘提示与菜单用）。
fn display_addr(listen: &str) -> String {
    let (host, port) = split_listen(listen);
    format!("{}:{}", host, port)
}

/// 拆分监听地址，通配主机名归一为 127.0.0.1。
fn split_listen(listen: &str) -> (String, String) {
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) => (
            h.trim().trim_start_matches('[').trim_end_matches(']').to_string(),
            p.trim().to_string(),
        ),
        None => ("127.0.0.1".to_string(), "3066".to_string()),
    };
    let host = if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "127.0.0.1".to_string()
    } else {
        host
    };
    (host, port)
}

/// 等待托盘「退出服务」被触发。
async fn wait_stop(stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 收到 Ctrl+C 或托盘退出指令时优雅退出。
async fn shutdown_signal(stop: Arc<AtomicBool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = wait_stop(stop) => {},
    }
    logx::info("收到退出信号，开始优雅关闭…");
}
