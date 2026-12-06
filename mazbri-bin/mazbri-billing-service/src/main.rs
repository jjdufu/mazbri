mod config;
mod server;
mod tarpc_service;
use crate::config::BillingServiceConfig;
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_service::{init_service_runtime, run_toml_config_service};
use std::net::SocketAddr;

fn assert_port_available(addr: SocketAddr, label: &str) -> Result<()> {
    std::net::TcpListener::bind(addr)
        .map(drop)
        .map_err(|e| anyhow::anyhow!("Failed to reserve {label} at {addr} before startup: {e}"))
}

#[allow(clippy::too_many_lines)]
#[tokio::main]
async fn main() -> Result<()> {
    run_toml_config_service::<BillingServiceConfig, _, _>(|ctx| async move {
        let runtime = init_service_runtime(ctx)?;
        tracing::info!("Mazbri Billing Service starting...");
        tracing::info!("Configuration: {:?}", runtime.ctx.config.server);
        let server_addr = runtime.ctx.config.server.socket_addr()?;
        assert_port_available(server_addr, "billing tarpc server")?;
        if runtime.ctx.config.admin.enabled {
            let admin_addr = runtime.ctx.config.admin.socket_addr()?;
            assert_port_available(admin_addr, "billing admin server")?;
        }
        let db = create_pool(&runtime.ctx.config.database, None).await?;
        tracing::info!(
            max_connections = runtime.ctx.config.database.max_connections,
            acquire = ?runtime.ctx.config.database.acquire_timeout(),
            "Connected to billing write database"
        );
        let db_read = if let Some(ref read_cfg) = runtime.ctx.config.database_read {
            let pool = create_pool(read_cfg, None).await?;
            tracing::info!(
                max_connections = read_cfg.max_connections,
                acquire = ?read_cfg.acquire_timeout(),
                "Connected to billing read database (dual-pool)"
            );
            pool
        } else {
            tracing::warn!("database_read not configured; balance precheck shares the write pool");
            db.clone()
        };
        let admin_state = runtime.start_admin(&runtime.ctx.config.admin, Some(db.clone()))?;
        let cleanup_cfg = runtime.ctx.config.cleanup.clone();
        if cleanup_cfg.enabled {
            let cleanup_db = db.clone();
            tracing::info!(
                interval_secs = cleanup_cfg.interval_secs,
                outbox_retention_secs = cleanup_cfg.outbox_retention_secs,
                charge_queue_retention_secs = cleanup_cfg.charge_queue_retention_secs,
                batch_size = cleanup_cfg.batch_size,
                "Billing terminal queue cleanup task started"
            );
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_secs(cleanup_cfg.interval_secs));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let outbox_ret = i64::try_from(cleanup_cfg.outbox_retention_secs).unwrap_or(i64::MAX);
                let queue_ret =
                    i64::try_from(cleanup_cfg.charge_queue_retention_secs).unwrap_or(i64::MAX);
                let batch_limit = cleanup_cfg.batch_size;
                let batch_limit_u64 = u64::try_from(batch_limit).unwrap_or(5000);
                loop {
                    interval.tick().await;
                    let mut outbox_deleted: u64 = 0;
                    loop {
                        let res = sqlx::query(
                            r"
                            DELETE FROM mazbri_billing.usage_outbox
                            WHERE id IN (
                                SELECT id FROM mazbri_billing.usage_outbox
                                WHERE status = 'processed'
                                  AND processed_at < NOW() - make_interval(secs => $1::double precision)
                                ORDER BY processed_at ASC
                                LIMIT $2 FOR UPDATE SKIP LOCKED
                            )
                            ",
                        )
                        .bind(outbox_ret)
                        .bind(batch_limit)
                        .execute(&*cleanup_db)
                        .await;
                        match res {
                            Ok(done) => {
                                let n = done.rows_affected();
                                outbox_deleted += n;
                                if n < batch_limit_u64 {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "usage_outbox cleanup batch failed");
                                break;
                            }
                        }
                    }
                    let mut queue_deleted: u64 = 0;
                    loop {
                        let res = sqlx::query(
                            r"
                            DELETE FROM mazbri_billing.usage_charge_queue
                            WHERE id IN (
                                SELECT id FROM mazbri_billing.usage_charge_queue
                                WHERE status = 'completed'
                                  AND processed_at < NOW() - make_interval(secs => $1::double precision)
                                ORDER BY processed_at ASC
                                LIMIT $2 FOR UPDATE SKIP LOCKED
                            )
                            ",
                        )
                        .bind(queue_ret)
                        .bind(batch_limit)
                        .execute(&*cleanup_db)
                        .await;
                        match res {
                            Ok(done) => {
                                let n = done.rows_affected();
                                queue_deleted += n;
                                if n < batch_limit_u64 {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "usage_charge_queue cleanup batch failed");
                                break;
                            }
                        }
                    }
                    if outbox_deleted > 0 || queue_deleted > 0 {
                        tracing::info!(
                            outbox_deleted,
                            queue_deleted,
                            outbox_retention_secs = cleanup_cfg.outbox_retention_secs,
                            charge_queue_retention_secs = cleanup_cfg.charge_queue_retention_secs,
                            "Cleaned up terminal billing queue rows"
                        );
                    }
                    match sqlx::query_scalar::<_, i32>(
                        "SELECT mazbri_billing.maintain_usage_records_partitions(0, 3, $1)",
                    )
                    .bind(cleanup_cfg.usage_records_retention_days)
                    .fetch_one(&*cleanup_db)
                    .await
                    {
                        Ok(changed) if changed > 0 => {
                            tracing::info!(
                                changed,
                                retention_days = cleanup_cfg.usage_records_retention_days,
                                "Maintained usage_records daily partitions"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "usage_records partition maintenance failed"
                            );
                        }
                    }
                }
            });
        }
        mazbri_billing::register_billing_metrics()
            .map_err(|e| anyhow::anyhow!("Failed to register billing metrics: {e}"))?;
        tracing::info!("计费指标已注册");
        mazbri_core::metrics::init_service_metrics("mazbri-billing");
        let addr = runtime.ctx.config.server.socket_addr()?;
        tracing::info!("tarpc server listening on {} (mTLS mandatory)", addr);
        let worker_config = runtime.ctx.config.worker.clone();
        let server_future = server::serve(
            addr,
            db,
            db_read,
            runtime.service_name.as_str().to_owned(),
            Some(runtime.ctx.tls_acceptor.clone()),
            server::Durability {
                worker: worker_config,
                usage_events: runtime.ctx.config.usage_events.clone(),
                reconcile: runtime.ctx.config.reconcile.clone(),
                pipeline_health: runtime.ctx.config.pipeline_health.clone(),
            },
            runtime.ctx.config.server.max_connections,
        );
        Ok(runtime.into_output(admin_state, server_future))
    })
    .await
}
