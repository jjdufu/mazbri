use tokio::signal;
use tracing::info;

pub async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = signal::ctrl_c() => {
                        info!("收到 Ctrl+C，启动优雅关闭");
                    }
                    _ = sigterm.recv() => {
                        info!("收到 SIGTERM，启动优雅关闭");
                    }
                }
            }
            Err(e) => {
                tracing::warn!("无法设置 SIGTERM 处理器: {e}，仅使用 Ctrl+C");
                let _ = signal::ctrl_c().await;
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = signal::ctrl_c().await;
    }
}
