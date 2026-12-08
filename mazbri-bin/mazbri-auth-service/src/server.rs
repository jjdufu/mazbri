use crate::tarpc_service::AuthTarpcService;
use anyhow::Result;
use mazbri_rpc::auth::AuthService;
use mazbri_tls::TlsAcceptor;
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;

pub struct PlatformListen {
    pub pool: Arc<PgPool>,
    pub database: mazbri_core::DatabaseConfig,
    pub config_watch: mazbri_core::config_watch::ConfigWatchConfig,
}

pub async fn serve(
    addr: SocketAddr,
    db: Arc<PgPool>,
    auth_config: mazbri_auth::AuthServiceConfig,
    tls_acceptor: Option<TlsAcceptor>,
    max_connections: u32,
    platform: Option<PlatformListen>,
    shutdown_token: mazbri_service::CancellationToken,
) -> Result<()> {
    info!(
        "Starting tarpc auth server on {} (max connections: {})",
        addr, max_connections
    );
    let service = if let Some(platform) = platform.as_ref() {
        AuthTarpcService::with_whitelist_db(db, platform.pool.clone(), auth_config)
    } else {
        tracing::warn!("platform_database 未配置，IP 白名单仍读认证库，无法监听平台库通知");
        AuthTarpcService::new(db, auth_config)
    };
    if let Some(platform) = platform {
        let whitelist = service.ip_whitelist();
        let validator = service.api_key_validator();
        let tenant_service = service.clone();
        let platform_pool = (*platform.pool).clone();
        let platform_db_cfg = platform.database;
        let config_watch = platform.config_watch;
        mazbri_core::config_watch::spawn_config_watch(
            platform_pool.clone(),
            platform_db_cfg.clone(),
            config_watch.clone(),
            mazbri_core::config_watch::AUTH_WHITELIST_VERSION_KEY,
            "auth-whitelist",
            move || {
                let whitelist = whitelist.clone();
                async move {
                    whitelist.invalidate_all();
                }
            },
        );
        info!("IP whitelist config watch started");
        mazbri_core::config_watch::spawn_config_watch(
            platform_pool,
            platform_db_cfg,
            config_watch,
            mazbri_core::config_watch::AUTH_API_KEY_VERSION_KEY,
            "auth-api-key",
            move || {
                let validator = validator.clone();
                let tenant_service = tenant_service.clone();
                async move {
                    validator.invalidate_all_validation_cache();
                    tenant_service.invalidate_all_tenant_cache();
                }
            },
        );
        info!("API key & tenant cache config watch started");
    }

    let api_key_validator = service.api_key_validator();
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: AuthTarpcService, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    api_key_validator.shutdown().await;
    info!("认证服务关闭完成");
    Ok(())
}
