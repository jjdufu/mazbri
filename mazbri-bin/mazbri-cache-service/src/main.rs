mod config;
mod server;
mod tarpc_service;

use crate::config::CacheServiceConfig;
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_service::{init_service_runtime, run_toml_config_service};

#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-cache");
    run_toml_config_service::<CacheServiceConfig, _, _>(|ctx| async move {
        let runtime = init_service_runtime(ctx)?;
        tracing::info!("Mazbri Cache Service starting...");
        tracing::info!("Configuration: {:?}", runtime.ctx.config.server);
        if let Err(e) = mazbri_cache::register_cache_metrics() {
            tracing::warn!("Failed to register cache metrics: {}", e);
        } else {
            tracing::info!("Cache metrics registered successfully");
        }
        let db = create_pool(&runtime.ctx.config.database, None).await?;
        tracing::info!("Connected to database");
        let platform_watch = if let Some(ref platform_cfg) = runtime.ctx.config.platform_database {
            let pool = create_pool(platform_cfg, None).await?;
            tracing::info!("Connected to platform database for cache_l1_version watch");
            Some((
                pool,
                platform_cfg.clone(),
                runtime.ctx.config.config_watch.clone(),
            ))
        } else {
            None
        };
        let admin_state = runtime.start_admin(&runtime.ctx.config.admin, Some(db.clone()))?;
        let cache_config = mazbri_cache::CacheConfig {
            default_ttl: runtime.ctx.config.cache.default_ttl,
            max_cache_size: runtime.ctx.config.cache.max_cache_size,
            max_entry_size: 1024 * 1024,
            api_ttl: runtime.ctx.config.cache.api_ttl.clone(),
            tenant_isolated: runtime.ctx.config.cache.tenant_isolated,
        };
        let addr = runtime.ctx.config.server.socket_addr()?;
        let redis = mazbri_core::redis::RedisClient::connect_with_config(&runtime.ctx.config.redis)
            .await
            .map_err(|error| anyhow::anyhow!("Failed to connect to Redis: {error}"))?;
        tracing::info!("tarpc server listening on {} (mTLS mandatory)", addr);
        let server_future = server::serve(server::CacheServeOptions {
            addr,
            db,
            platform_watch,
            cache_config,
            redis,
            tls_acceptor: Some(runtime.ctx.tls_acceptor.clone()),
            max_connections: runtime.ctx.config.server.max_connections,
            shutdown_token: runtime.shutdown_token(),
        });
        Ok(runtime.into_graceful_output(admin_state, server_future))
    })
    .await
}
