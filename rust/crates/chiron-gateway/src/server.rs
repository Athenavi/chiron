//! 服务启动：绑定 TCP、交给 `axum::serve`，并支持 Ctrl-C 优雅关闭。
//!
//! 必须用 `into_make_service_with_connect_info::<SocketAddr>()` 发布服务：
//! 本地免口令引导需要 `ConnectInfo<SocketAddr>` 才能拿到“来源是否本机”。

use std::net::SocketAddr;

use tracing::{info, warn};

use crate::AppState;
use crate::config::Config;
use crate::error::GatewayError;
use crate::router::router;

/// 初始化日志输出（幂等：重复调用时忽略错误）。
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .try_init();
}

/// 启动网关：绑定 `config.bind_addr`，直到收到 Ctrl-C 后优雅关闭。
pub async fn serve(config: Config) -> Result<(), GatewayError> {
    let addr = config.bind_addr;
    let app = router(AppState::from_config(&config));

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|source| GatewayError::Bind { addr, source })?;

    info!(%addr, "chiron-gateway listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(|source| GatewayError::Serve { source })?;

    info!("chiron-gateway stopped");
    Ok(())
}

/// 等待关闭信号（Ctrl-C）。信号注册失败时不阻塞关闭流程，只记录告警。
async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("received ctrl-c, shutting down gracefully"),
        Err(error) => warn!(%error, "failed to listen for ctrl-c, continuing to run"),
    }
}
