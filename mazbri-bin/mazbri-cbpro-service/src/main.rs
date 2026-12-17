mod cache;
mod config;
mod db;
mod manager;
mod server;
mod tarpc_service;
use crate::config::CBProServiceConfig;
use crate::db::RedisFallbackRepository;
use crate::manager::FallbackManager;
use crate::tarpc_service::CBProServiceImpl;
use anyhow::Result;
use mazbri_service::{init_service_runtime, run_toml_config_service};
use std::sync::Arc;
#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-cbpro");
    run_toml_config_service::<CBProServiceConfig, _, _>(|ctx| async move {
        let runtime = init_service_runtime(ctx)?;
        tracing::info!("Mazbri CBPro Service starting...");
        tracing::info!(
            "Server config: {}:{}",
            runtime.ctx.config.server.host,
            runtime.ctx.config.server.port
        );
        let redis = Arc::new(RedisFallbackRepository::new(
            mazbri_core::redis::RedisClient::connect_with_config(&runtime.ctx.config.redis)
                .await
                .map_err(|error| anyhow::anyhow!("Failed to connect to Redis: {error}"))?,
        ));
        tracing::info!("Redis connection established");
        let platform_db = if let Some(ref db_cfg) = runtime.ctx.config.platform_database {
            let pool = mazbri_core::create_pool(db_cfg, None).await?;
            tracing::info!("Platform database pool established for CBPro cold-tier snapshots");
            Some(pool)
        } else {
            tracing::info!("No platform_database configured; CBPro running in L1+Redis mode");
            None
        };
        let admin_state =
            runtime.start_admin(&runtime.ctx.config.admin, platform_db.clone())?;
        mazbri_core::metrics::register_cbpro_metrics()
            .map_err(|e| anyhow::anyhow!("Failed to register cbpro metrics: {e}"))?;
        tracing::info!("CBPro 指标已注册");
        let manager = Arc::new(FallbackManager::new(
            &runtime.ctx.config,
            Some(redis),
            platform_db,
        ));
        tracing::info!("Fallback manager initialized with tiered snapshot cache");
        let service = CBProServiceImpl::new(manager);
        let addr = runtime.ctx.config.server.socket_addr()?;
        tracing::info!(
            "tarpc server listening on {} (mTLS mandatory, max connections: {})",
            addr,
            runtime.ctx.config.server.max_connections
        );
        let server_future = server::serve(
            addr,
            service,
            runtime.ctx.tls_acceptor.clone(),
            runtime.ctx.config.server.max_connections,
            runtime.shutdown_token(),
        );
        Ok(runtime.into_graceful_output(admin_state, server_future))
    })
    .await
}
