use qq_companion_rs::build_router;
use qq_companion_rs::config::BridgeConfig;
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cfg = match BridgeConfig::from_env() {
        Ok(c) => c,
        Err(err) => {
            error!(error = %err, "配置强校验未通过，前台管家拒绝启动（请检查 .env 必填项与密钥）");
            std::process::exit(1);
        }
    };

    let store = match Store::open(&cfg.data_dir, cfg.timezone_offset_hours) {
        Ok(s) => s,
        Err(err) => {
            error!(error = %err, "初始化本地 SQLite 状态库失败");
            std::process::exit(1);
        }
    };

    let svc = match BridgeService::new(cfg.clone(), store.clone()) {
        Ok(s) => s,
        Err(err) => {
            error!(error = %err, "初始化桥接服务与 HTTP 客户端失败");
            std::process::exit(1);
        }
    };

    // 定期清理过期临时缓存与旧台账（永不删除长期人物档案 memory_profiles 与长期笔记 memory_notes）
    spawn_maintenance_task(svc.clone());

    let bind_addr = cfg.bind_addr.clone();
    let svc_for_shutdown = svc.clone();
    let app = build_router(svc);

    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            error!(bind = %bind_addr, error = %err, "绑定监听端口失败");
            std::process::exit(1);
        }
    };

    info!(
        bind = %bind_addr,
        ws_path = %cfg.onebot_ws_path,
        allowed_groups = cfg.allowed_group_ids.len(),
        window = format!("{}->{}", cfg.group_window_min, cfg.group_window_max),
        cache_mode = %cfg.cache_mode.as_str(),
        "QQ 私人聊天伴侣 · Rust 前台管家已就绪，等待 NapCat 接入"
    );

    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(svc_for_shutdown))
        .await
    {
        error!(error = %err, "服务运行异常退出");
        std::process::exit(1);
    }

    store.checkpoint_wal_truncate();
    info!("收到退出信号，Rust 前台管家已安全排空并停止");
}

fn spawn_maintenance_task(svc: BridgeService) {
    tokio::spawn(async move {
        let mut shutdown_rx = svc.subscribe_shutdown();
        // 启动 5 分钟后执行首次轻量巡检，之后每 6 小时执行一次，避开刚重启高峰
        let first_tick = tokio::time::Instant::now() + Duration::from_secs(300);
        let mut interval = tokio::time::interval_at(first_tick, Duration::from_secs(6 * 3600));
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let store = svc.store.clone();
                    let now_ts = svc.now_ts();
                    let _ = tokio::task::spawn_blocking(move || {
                        match store.run_maintenance(now_ts) {
                            Ok(rep) => info!(
                                pruned_ledger = rep.pruned_ledger,
                                pruned_video = rep.pruned_video_cache,
                                pruned_meme = rep.pruned_meme_cache,
                                pruned_cooldowns = rep.pruned_cooldowns,
                                pruned_counters = rep.pruned_daily_counters,
                                "SQLite 定期维护巡检完成（长期档案与笔记永久保留）"
                            ),
                            Err(err) => warn!(error = %err, "SQLite 定期维护巡检失败"),
                        }
                    }).await;
                }
            }
        }
    });
}

async fn shutdown_signal(svc: BridgeService) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("收到停机信号，先停接新消息并保持 WS 回执通道排空在途回复（最长 8 秒）...");
    svc.begin_drain();
    svc.wait_inflight_drain(Duration::from_secs(8)).await;
    svc.trigger_shutdown();
}
