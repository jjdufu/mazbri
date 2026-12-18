mod config;
mod server;
mod tarpc_service;
use crate::config::{BillingServiceConfig, CleanupConfig};
use anyhow::Result;
use mazbri_core::create_pool;
use mazbri_service::{init_service_runtime, run_toml_config_service};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;

fn assert_port_available(addr: SocketAddr, label: &str) -> Result<()> {
    std::net::TcpListener::bind(addr)
        .map(drop)
        .map_err(|e| anyhow::anyhow!("Failed to reserve {label} at {addr} before startup: {e}"))
}

async fn precreate_dedup_partitions_on_startup(db: &PgPool, retention_days: i32) -> Result<()> {
    let from_offset = -retention_days.max(1);
    let changed: i32 = sqlx::query_scalar(
        "SELECT mazbri_billing.maintain_billing_event_dedup_partitions($1, 7, $2)",
    )
    .bind(from_offset)
    .bind(retention_days)
    .fetch_one(db)
    .await
    .map_err(|e| {
        anyhow::anyhow!(
            "Startup billing_event_dedup partition maintenance ({from_offset}, 7, {retention_days}) failed: {e}"
        )
    })?;
    tracing::info!(
        changed,
        from_offset,
        retention_days,
        "Pre-maintained billing_event_dedup daily partitions before spawning workers"
    );
    Ok(())
}

async fn drain_terminal_table_rows(
    db: &PgPool,
    sql: &'static str,
    retention_secs: i64,
    batch_limit: i64,
) -> Result<u64, sqlx::Error> {
    let batch_limit_u64 = u64::try_from(batch_limit).unwrap_or(5000);
    let mut deleted: u64 = 0;
    loop {
        let done = sqlx::query(sql)
            .bind(retention_secs)
            .bind(batch_limit)
            .execute(db)
            .await?;
        let n = done.rows_affected();
        deleted += n;
        if n < batch_limit_u64 {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(deleted)
}

const DELETE_PROCESSED_OUTBOX_SQL: &str = r"
    DELETE FROM mazbri_billing.usage_outbox
    WHERE id IN (
        SELECT id FROM mazbri_billing.usage_outbox
        WHERE status = 'processed'
          AND processed_at < NOW() - make_interval(secs => $1::double precision)
        ORDER BY processed_at ASC
        LIMIT $2 FOR UPDATE SKIP LOCKED
    )
";

fn spawn_terminal_queue_cleanup(cleanup_db: Arc<PgPool>, cleanup_cfg: &CleanupConfig) {
    if !cleanup_cfg.enabled {
        return;
    }
    let interval_secs = cleanup_cfg.interval_secs;
    let outbox_retention_secs = cleanup_cfg.outbox_retention_secs;
    let batch_limit = cleanup_cfg.batch_size;
    let dedup_retention_days = cleanup_cfg.dedup_retention_days;
    tracing::info!(
        interval_secs,
        outbox_retention_secs,
        batch_size = batch_limit,
        "Billing terminal queue cleanup task started"
    );
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let outbox_ret = i64::try_from(outbox_retention_secs).unwrap_or(i64::MAX);
        loop {
            interval.tick().await;
            let outbox_deleted = match drain_terminal_table_rows(
                &cleanup_db,
                DELETE_PROCESSED_OUTBOX_SQL,
                outbox_ret,
                batch_limit,
            )
            .await
            {
                Ok(n) => n,
                Err(err) => {
                    tracing::warn!(error = %err, "usage_outbox cleanup batch failed");
                    0
                }
            };
            if outbox_deleted > 0 {
                tracing::info!(
                    outbox_deleted,
                    outbox_retention_secs,
                    "Cleaned up terminal billing queue rows"
                );
            }
            match sqlx::query(
                "DELETE FROM mazbri_billing.billing_pipeline_minute_stats \
                 WHERE bucket_1m < NOW() - INTERVAL '48 hours'",
            )
            .execute(&*cleanup_db)
            .await
            {
                Ok(res) if res.rows_affected() > 0 => {
                    tracing::debug!(
                        deleted = res.rows_affected(),
                        "Cleaned up expired billing_pipeline_minute_stats rows (>48h)"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "billing_pipeline_minute_stats cleanup failed"
                    );
                }
            }
            match sqlx::query_scalar::<_, i32>(
                "SELECT mazbri_billing.maintain_billing_event_dedup_partitions(0, 7, $1)",
            )
            .bind(dedup_retention_days)
            .fetch_one(&*cleanup_db)
            .await
            {
                Ok(changed) if changed > 0 => {
                    tracing::info!(
                        changed,
                        retention_days = dedup_retention_days,
                        "Maintained billing_event_dedup daily partitions"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "billing_event_dedup partition maintenance failed"
                    );
                }
            }
        }
    });
}

const ROLLUP_DELTA_FOLD_INTERVAL_SECS: u64 = 60;

fn spawn_rollup_delta_folder(
    db: Arc<PgPool>,
    shutdown: mazbri_service::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(
            ROLLUP_DELTA_FOLD_INTERVAL_SECS,
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match mazbri_billing::rollup::fold_rollup_deltas_once(&db).await {
                        Ok(stats) if stats.usage_rows_folded > 0 || stats.daily_rows_folded > 0 => {
                            tracing::debug!(
                                usage_rows = stats.usage_rows_folded,
                                daily_rows = stats.daily_rows_folded,
                                "Folded billing rollup delta rows"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(error = %err, "billing rollup delta fold tick failed");
                        }
                    }
                }
                () = shutdown.cancelled() => {
                    if let Err(err) = mazbri_billing::rollup::fold_rollup_deltas_once(&db).await {
                        tracing::warn!(error = %err, "final billing rollup delta fold on shutdown failed");
                    }
                    break;
                }
            }
        }
    })
}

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
        precreate_dedup_partitions_on_startup(&db, runtime.ctx.config.cleanup.dedup_retention_days)
            .await?;
        let admin_state = runtime.start_admin(&runtime.ctx.config.admin, Some(db.clone()))?;
        spawn_terminal_queue_cleanup(db.clone(), &runtime.ctx.config.cleanup);
        let rollup_handle = spawn_rollup_delta_folder(db.clone(), runtime.shutdown_token());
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
            runtime.ctx.tls_acceptor.clone(),
            server::Durability {
                worker: worker_config,
                usage_events: runtime.ctx.config.usage_events.clone(),
                billing_charges_kafka: runtime.ctx.config.billing_charges_kafka.clone(),
                reconcile: runtime.ctx.config.reconcile.clone(),
                pipeline_health: runtime.ctx.config.pipeline_health.clone(),
                dedup_retention_days: runtime.ctx.config.cleanup.dedup_retention_days,
            },
            runtime.ctx.config.server.max_connections,
            runtime.shutdown_token(),
        );
        let server_future = async move {
            let result = server_future.await;
            if tokio::time::timeout(std::time::Duration::from_secs(10), rollup_handle)
                .await
                .is_err()
            {
                tracing::warn!("Timed out waiting for final billing rollup delta fold on shutdown");
            }
            result
        };
        Ok(runtime.into_graceful_output(admin_state, server_future))
    })
    .await
}
