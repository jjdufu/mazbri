mod config;
mod server;
mod tarpc_service;
use crate::config::AuthServiceConfig;
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_service::{init_service_runtime, run_toml_config_service};
#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-auth");
    run_toml_config_service::<AuthServiceConfig, _, _>(|ctx| async move {
        let runtime = init_service_runtime(ctx)?;
        tracing::info!("Mazbri Authentication Service starting...");
        tracing::info!("Server configuration: {:?}", runtime.ctx.config.server);
        let db = create_pool(&runtime.ctx.config.database, None).await?;
        tracing::info!("Connected to database");
        let platform = if let Some(platform_database) = runtime.ctx.config.platform_database.clone()
        {
            Some(server::PlatformListen {
                pool: create_pool(&platform_database, None).await?,
                database: platform_database,
                config_watch: runtime.ctx.config.config_watch.clone(),
            })
        } else {
            None
        };
        mazbri_core::warm_and_spawn_root_material_keyring(
            &runtime.ctx.tls_config.cert_service_url,
            &runtime.ctx.tls_config.cert_service_token,
            "mazbri-auth",
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to warm root material keyring: {e}"))?;
        let auth_config = mazbri_auth::AuthServiceConfig {
            api_key_prefix_length: runtime.ctx.config.auth.api_key_prefix_length,
            enable_ip_whitelist: runtime.ctx.config.auth.enable_ip_whitelist,
            validation_cache_ttl_secs: runtime.ctx.config.auth.validation_cache_ttl_secs,
            validation_cache_max_entries: runtime.ctx.config.auth.validation_cache_max_entries,
            argon2_max_concurrency: runtime.ctx.config.auth.argon2_max_concurrency,
        };
        mazbri_auth::register_auth_metrics()
            .map_err(|e| anyhow::anyhow!("Failed to register auth metrics: {e}"))?;
        tracing::info!("认证指标已注册");
        let service = if let Some(platform) = platform.as_ref() {
            tarpc_service::AuthTarpcService::with_whitelist_db(
                db.clone(),
                platform.pool.clone(),
                auth_config,
            )
        } else {
            tracing::warn!(
                "platform_database 未配置，租户状态与 IP 白名单仍读认证库，无法监听平台库通知"
            );
            tarpc_service::AuthTarpcService::new(db.clone(), auth_config)
        };
        let shutdown_token = runtime.shutdown_token();
        server::warm_startup_caches(&service, &shutdown_token).await;
        server::spawn_periodic_cache_refresh(&service, shutdown_token.clone());
        if let Some(platform) = platform {
            server::spawn_config_watches(&service, platform);
        }
        let admin_state = runtime.start_admin(&runtime.ctx.config.admin, Some(db))?;
        let addr = runtime.ctx.config.server.socket_addr()?;
        tracing::info!("tarpc server listening on {} (mTLS mandatory)", addr);
        let server_future = server::serve(
            addr,
            service,
            Some(runtime.ctx.tls_acceptor.clone()),
            runtime.ctx.config.server.max_connections,
            shutdown_token,
        );
        Ok(runtime.into_graceful_output(admin_state, server_future))
    })
    .await
}
