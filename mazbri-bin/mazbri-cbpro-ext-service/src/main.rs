mod archive_consumer;
mod config;
mod db;
mod manager;
mod pdf_worker;
mod runtime;
mod server;
mod snapshot_gc;
mod tarpc_service;

use crate::archive_consumer::ArchiveConsumer;
use crate::config::CBProExtServiceConfig;
use crate::db::CbProExtRepository;
use crate::manager::CbProExtManager;
use crate::pdf_worker::PdfWorker;
use crate::snapshot_gc::SnapshotGcWorker;
use crate::tarpc_service::CBProExtServiceImpl;
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_payload_vault::{KeyringProvider, PayloadVaultStore, S3VaultStore};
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

async fn init_vault_dependencies(
    vault_cfg: Option<&mazbri_payload_vault::VaultConfig>,
    cert_service_url: &str,
    cert_service_token: &str,
) -> Result<Option<(Arc<dyn PayloadVaultStore>, KeyringProvider)>> {
    let Some(vault_cfg) = vault_cfg else {
        return Ok(None);
    };
    let store: Arc<dyn PayloadVaultStore> = Arc::new(
        S3VaultStore::new(vault_cfg.clone())
            .map_err(|e| anyhow::anyhow!("Failed to build S3VaultStore: {e}"))?,
    );
    let keyring = KeyringProvider::new(cert_service_url, cert_service_token)
        .map_err(|e| anyhow::anyhow!("Failed to initialize KeyringProvider: {e}"))?;
    if let Err(err) = keyring.warm().await {
        tracing::warn!(
            error = %err,
            "Initial KeyringProvider warmup failed; will lazy-refresh on demand"
        );
    }
    tracing::info!("PayloadVault S3 store & KeyringProvider initialized");
    Ok(Some((store, keyring)))
}

type BackgroundHandles = (
    Option<tokio::task::JoinHandle<()>>,
    Option<tokio::task::JoinHandle<()>>,
    Option<tokio::task::JoinHandle<()>>,
);

fn spawn_vault_workers(
    vault_deps: Option<(Arc<dyn PayloadVaultStore>, KeyringProvider)>,
    archive_cfg: Option<crate::config::ArchiveConsumerConfig>,
    platform_db: &sqlx::PgPool,
    redis_client: Option<mazbri_core::redis::RedisClient>,
    ssrf_checker: mazbri_core::net::SsrfChecker,
    shutdown_token: &mazbri_service::CancellationToken,
) -> Result<BackgroundHandles> {
    let (Some((vault_store, keyring)), Some(archive_cfg)) = (vault_deps, archive_cfg) else {
        return Ok((None, None, None));
    };
    let archive_h = ArchiveConsumer::new(
        archive_cfg.clone(),
        platform_db.clone(),
        redis_client.clone(),
        Arc::clone(&vault_store),
        keyring.clone(),
    )
    .spawn(shutdown_token.clone());
    let pdf_h = PdfWorker::new(
        platform_db.clone(),
        redis_client,
        vault_store,
        keyring,
        ssrf_checker,
        archive_cfg.fallback_grace_secs,
        archive_cfg.hot_cache_max_ttl_secs,
    )?
    .spawn(shutdown_token.clone());
    let gc_h = SnapshotGcWorker::new(
        platform_db.clone(),
        archive_cfg.fallback_grace_secs,
        archive_cfg.snapshot_retention_days,
        archive_cfg.gc_interval_secs,
        archive_cfg.gc_batch_size,
    )
    .spawn(shutdown_token.clone());
    Ok((Some(archive_h), Some(pdf_h), Some(gc_h)))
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
        tracing::info!("Connecting to platform database...");
        let platform_db = create_pool(&runtime.ctx.config.platform_database, None).await?;
        let admin_state =
            runtime.start_admin(&runtime.ctx.config.admin, Some(platform_db.clone()))?;
        let redis_client = if let Some(ref redis_cfg) = runtime.ctx.config.redis {
            let client = mazbri_core::redis::RedisClient::connect_with_config(redis_cfg)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to connect to Redis: {e}"))?;
            tracing::info!("Redis connection established for CBPro-Ext");
            Some(client)
        } else {
            None
        };
        let vault_deps = init_vault_dependencies(
            runtime.ctx.config.payload_vault.as_ref(),
            &runtime.ctx.tls_config.cert_service_url,
            &runtime.ctx.tls_config.cert_service_token,
        )
        .await?;
        runtime.ctx.config.ssrf.log_startup("mazbri-cbpro-ext");
        let ssrf_checker = runtime.ctx.config.ssrf.checker();

        let repo = Arc::new(CbProExtRepository::new(Some(platform_db.clone())));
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
        let (archive_handle, pdf_handle, gc_handle) = spawn_vault_workers(
            vault_deps,
            runtime.ctx.config.payload_archive.clone(),
            &platform_db,
            redis_client,
            ssrf_checker,
            &shutdown_token,
        )?;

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
            runtime.ctx.tls_acceptor.clone(),
            runtime.ctx.config.server.max_connections,
            shutdown_token,
        );
        let server_future = async move {
            let result = serve.await;
            let await_opt = |h: Option<tokio::task::JoinHandle<()>>| async move {
                if let Some(handle) = h {
                    let _ = handle.await;
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(
                    flush_handle,
                    await_opt(archive_handle),
                    await_opt(pdf_handle),
                    await_opt(gc_handle),
                )
            })
            .await;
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
