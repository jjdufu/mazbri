mod config;
mod db;
mod manager;
mod observations;
mod runtime;
mod server;
mod tarpc_service;

use crate::config::CBProExtServiceConfig;
use crate::db::CbProExtRepository;
use crate::manager::CbProExtManager;
use crate::tarpc_service::CBProExtServiceImpl;
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_service::{init_service_runtime, run_toml_config_service};
use std::sync::Arc;

fn spawn_decision_flush(
    manager: &Arc<CbProExtManager>,
    shutdown: mazbri_service::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let manager = Arc::clone(manager);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut missing_schema_logged = false;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    break;
                }
                _ = interval.tick() => {
                    if let Err(error) = manager.flush_dirty_runtime_decisions().await {
                        if crate::db::CbProExtRepository::is_missing_cbpro_schema_error(&error) {
                            if !missing_schema_logged {
                                tracing::info!(
                                    error = %error,
                                    "CBPro runtime_decisions schema is not initialized yet; flush worker waiting"
                                );
                                missing_schema_logged = true;
                            }
                        } else {
                            tracing::warn!(error = %error, "Runtime decision batch flush failed");
                        }
                    } else if missing_schema_logged {
                        tracing::info!(
                            "CBPro runtime_decisions schema became available; flush worker resumed"
                        );
                        missing_schema_logged = false;
                    }
                }
            }
        }
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-cbpro-ext");
    run_toml_config_service::<CBProExtServiceConfig, _, _>(|ctx| async move {
        let runtime = init_service_runtime(ctx)?;
        tracing::info!("Mazbri CBPro-Ext Service starting...");
        tracing::info!(
            "Server config: {}:{}",
            runtime.ctx.config.server.host,
            runtime.ctx.config.server.port
        );
        mazbri_core::register_metrics()
            .map_err(|e| anyhow::anyhow!("Failed to register metrics: {e}"))?;
        let platform_db = if let Some(ref platform_config) = runtime.ctx.config.platform_database {
            tracing::info!("Connecting to platform database...");
            Some(create_pool(platform_config, None).await?)
        } else {
            None
        };
        let admin_state = runtime.start_admin(&runtime.ctx.config.admin, platform_db.clone())?;
        let repo = Arc::new(CbProExtRepository::new(platform_db.clone()));
        let manager = Arc::new(CbProExtManager::new(runtime.ctx.config.clone(), repo));
        if let Err(error) = manager.refresh_runtime_decisions_from_db().await {
            if crate::db::CbProExtRepository::is_missing_cbpro_schema_error(&error) {
                tracing::info!(
                    error = % error,
                    "CBPro schema is not initialized yet; runtime decision restore skipped"
                );
            } else {
                tracing::warn!(error = % error, "Failed to restore runtime decisions from DB");
            }
        }
        let shutdown_token = runtime.shutdown_token();
        let flush_handle = spawn_decision_flush(&manager, shutdown_token.clone());
        let manager_for_shutdown = Arc::clone(&manager);
        let service = CBProExtServiceImpl::new(manager);
        let addr = runtime.ctx.config.server.socket_addr()?;
        tracing::info!(
            "CBPro-Ext tarpc server listening on {} (mTLS mandatory, max connections: {})",
            addr,
            runtime.ctx.config.server.max_connections
        );
        let serve = server::serve(
            addr,
            service,
            Some(runtime.ctx.tls_acceptor.clone()),
            runtime.ctx.config.server.max_connections,
            shutdown_token,
        );
        let server_future = async move {
            let result = serve.await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), flush_handle).await;
            if let Err(error) = manager_for_shutdown.flush_dirty_runtime_decisions().await
                && !crate::db::CbProExtRepository::is_missing_cbpro_schema_error(&error)
            {
                tracing::warn!(
                    error = %error,
                    "Final runtime decision flush during shutdown failed"
                );
            }
            result
        };
        Ok(runtime.into_graceful_output(admin_state, server_future))
    })
    .await
}
