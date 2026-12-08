#[macro_export]
macro_rules! run_tarpc_server {
    (
        $addr:expr, $service:expr, $tls_acceptor:expr, $max_connections:expr,
        $shutdown_token:expr, $serve_closure:expr
    ) => {{
        let addr: std::net::SocketAddr = $addr;
        let service = $service;
        let tls_acceptor: Option<mazbri_tls::TlsAcceptor> = $tls_acceptor;
        let max_connections: u32 = $max_connections;
        let shutdown_token: $crate::CancellationToken = $shutdown_token;
        async move {
            use futures::prelude::*;
            let semaphore =
                std::sync::Arc::new(tokio::sync::Semaphore::new(max_connections as usize));
            if let Some(acceptor) = tls_acceptor {
                tracing::info!(
                    "tarpc server listening on {} (TLS, max connections: {})",
                    addr,
                    max_connections
                );
                let serve_fn = $serve_closure;
                let listener = mazbri_tls::TlsTarpcListener::bind(addr, acceptor)
                    .await
                    .map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            format!("Failed to bind tarpc TLS server on {}: {}", addr, e),
                        )
                    })?;
                $crate::_serve_tarpc_listener!(
                    listener.listen(tarpc::tokio_serde::formats::Bincode::default),
                    service,
                    semaphore,
                    serve_fn,
                    shutdown_token
                );
            } else {
                tracing::info!(
                    "tarpc server listening on {} (plain TCP, max connections: {})",
                    addr,
                    max_connections
                );
                let serve_fn = $serve_closure;
                let stream = tarpc::serde_transport::tcp::listen(
                    addr,
                    tarpc::tokio_serde::formats::Bincode::default,
                )
                .await
                .map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!("Failed to bind tarpc TCP server on {}: {}", addr, e),
                    )
                })?;
                $crate::_serve_tarpc_listener!(
                    stream,
                    service,
                    semaphore,
                    serve_fn,
                    shutdown_token
                );
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        }
    }};
}
#[macro_export]
macro_rules! _serve_tarpc_listener {
    ($stream:expr, $service:expr, $semaphore:expr, $serve_fn:expr, $shutdown_token:expr) => {{
        const MAX_INFLIGHT_PER_CONNECTION: usize = 256;
        const MAX_INFLIGHT_GLOBAL: usize = 2048;
        let global_inflight =
            std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_GLOBAL));
        let mut conn_tasks = tokio::task::JoinSet::new();
        {
            let mut incoming = std::pin::pin!($stream.take_until($shutdown_token.cancelled()));
            while let Some(item) = incoming.next().await {
                while conn_tasks.try_join_next().is_some() {}
                let channel = match item {
                    Ok(channel) => {
                        tracing::info!("tarpc server accepted transport channel");
                        channel
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "tarpc server dropped failed transport");
                        continue;
                    }
                };
                let permit = match $semaphore.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("Semaphore closed, dropping connection: {}", e);
                        continue;
                    }
                };
                tracing::info!("tarpc server spawning channel task");
                let service = $service.clone();
                let serve_fn = $serve_fn.clone();
                let global_inflight = std::sync::Arc::clone(&global_inflight);
                let conn_shutdown = $shutdown_token.clone();
                let response_stream = serve_fn(service, channel);
                let conn_inflight = std::sync::Arc::new(tokio::sync::Semaphore::new(
                    MAX_INFLIGHT_PER_CONNECTION,
                ));
                conn_tasks.spawn(async move {
                    let _permit = permit;
                    tracing::info!("tarpc server response stream started");
                    response_stream
                        .take_until(conn_shutdown.cancelled())
                        .for_each(|response| {
                            let conn_inflight = std::sync::Arc::clone(&conn_inflight);
                            let global_inflight = std::sync::Arc::clone(&global_inflight);
                            async move {
                                let Ok(conn_permit) = conn_inflight.acquire_owned().await else {
                                    return;
                                };
                                let Ok(global_permit) = global_inflight.acquire_owned().await
                                else {
                                    return;
                                };
                                let response = async move {
                                    let _conn_permit = conn_permit;
                                    let _global_permit = global_permit;
                                    response.await
                                };
                                tokio::spawn($crate::panic_policy::recoverable(response));
                            }
                        })
                        .await;
                    tracing::info!("tarpc server response stream completed");
                });
            }
        }
        tracing::info!(
            "tarpc server stopped accepting connections, draining active streams and inflight requests"
        );
        while let Some(res) = conn_tasks.join_next().await {
            if let Err(err) = res {
                tracing::warn!(error = %err, "tarpc server channel task exited abnormally");
            }
        }
        if let Ok(permits) = global_inflight
            .acquire_many(u32::try_from(MAX_INFLIGHT_GLOBAL).expect("MAX_INFLIGHT_GLOBAL fits u32"))
            .await
        {
            drop(permits);
        }
        tracing::info!("tarpc server graceful drain complete");
    }};
}
#[cfg(test)]
mod tests {
    #[test]
    fn each_tarpc_response_task_is_a_recoverable_scope() {
        let source = include_str!("tarpc_server.rs");
        let start = source.find("macro_rules! _serve_tarpc_listener").unwrap();
        let end = source.find("#[cfg(test)]").unwrap();
        let listener = &source[start..end];
        let conn_spawns: Vec<_> = listener.match_indices("conn_tasks.spawn(").collect();
        assert_eq!(conn_spawns.len(), 1, "channel task managed by JoinSet");
        let spawns: Vec<_> = listener.match_indices("tokio::spawn(").collect();
        assert_eq!(spawns.len(), 1, "per-response task");
        // 每个响应 future 都必须包裹在可恢复范围内；通道任务（tarpc 自身框架）由 JoinSet 追踪。
        assert!(listener.contains("tokio::spawn($crate::panic_policy::recoverable(response))"));
    }
}
