use crate::config::WorkerConfig;
use crate::tarpc_service::BillingTarpcService;
use anyhow::Result;
use mazbri_billing::{QueueConfig, UsageOutboxWorker};
use mazbri_rpc::billing::BillingService as BillingServiceTrait;
use mazbri_tls::TlsAcceptor;
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;

/// L1 consumer + WAL-gated receipt publisher + L3 reconcile + pipeline health settings.
pub struct Durability {
    pub worker: WorkerConfig,
    pub usage_events: mazbri_billing::UsageEventsConfig,
    pub billing_charges_kafka: mazbri_billing::BillingChargesKafkaConfig,
    pub reconcile: mazbri_billing::ReconcileConfig,
    pub pipeline_health: mazbri_billing::PipelineHealthConfig,
    pub dedup_retention_days: i32,
}

pub async fn serve(
    addr: SocketAddr,
    db: Arc<PgPool>,
    tls_acceptor: Option<TlsAcceptor>,
    durability: Durability,
    max_connections: u32,
    shutdown_token: mazbri_service::CancellationToken,
) -> Result<()> {
    let worker_config = durability.worker.clone();
    info!(
        "Starting tarpc billing server on {} (max connections: {})",
        addr, max_connections
    );
    let (pub_shutdown_tx, pub_shutdown_rx) = tokio::sync::watch::channel(false);
    let (charge_publisher, pub_handle) = if durability.billing_charges_kafka.is_active() {
        let (publisher, handle) = mazbri_billing::BillingChargePublisher::spawn(
            durability.billing_charges_kafka.clone(),
            (*db).clone(),
            pub_shutdown_rx,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        info!(
            topic = %durability.billing_charges_kafka.topic,
            "BillingChargePublisher started"
        );
        (Some(publisher), Some(handle))
    } else {
        info!("BillingChargePublisher disabled by configuration");
        (None, None)
    };

    let node_id = hostname::get().map_or_else(
        |_| "unknown".to_string(),
        |h| h.to_string_lossy().to_string(),
    );
    let queue_config = QueueConfig {
        max_retries: worker_config.max_retries,
        retry_interval_secs: worker_config.retry_interval_secs,
        batch_size: worker_config.batch_size,
        max_concurrency: worker_config.max_concurrency,
        worker_loops: worker_config.worker_loops,
        idle_poll_ms: worker_config.idle_poll_ms,
        stale_processing_secs: worker_config.stale_processing_secs,
        worker_node_id: node_id,
    }
    .sanitized();
    let usage_outbox_worker = if worker_config.enabled {
        let batch_size = queue_config.batch_size;
        let max_concurrency = queue_config.max_concurrency;
        let worker_loops = queue_config.worker_loops;
        let idle_poll_ms = queue_config.idle_poll_ms;
        let mut worker = UsageOutboxWorker::with_config((*db).clone(), queue_config)
            .with_dedup_retention_days(durability.dedup_retention_days);
        if let Some(ref publisher) = charge_publisher {
            worker = worker.with_charge_publisher(publisher.clone());
        }
        worker.start().await;
        info!(
            batch_size,
            max_concurrency, worker_loops, idle_poll_ms, "UsageOutboxWorker started"
        );
        Some(worker)
    } else {
        info!("UsageOutboxWorker disabled by configuration");
        None
    };
    let (bg_shutdown_tx, bg_tasks) =
        spawn_durability_tasks(&durability, &db, charge_publisher.as_ref())?;
    let service = BillingTarpcService::new();
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: BillingTarpcService, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    let _ = bg_shutdown_tx.send(true);
    for t in bg_tasks {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), t).await;
    }
    if let Some(w) = usage_outbox_worker {
        w.stop().await;
    }
    let _ = pub_shutdown_tx.send(true);
    if let Some(h) = pub_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), h).await;
    }
    info!("计费服务关闭完成");
    Ok(())
}

/// Starts the L1 Redpanda consumer and the L3 reconcile job when enabled.
fn spawn_durability_tasks(
    durability: &Durability,
    db: &Arc<PgPool>,
    charge_publisher: Option<&mazbri_billing::BillingChargePublisher>,
) -> Result<(
    tokio::sync::watch::Sender<bool>,
    Vec<tokio::task::JoinHandle<()>>,
)> {
    let (bg_shutdown_tx, bg_shutdown_rx) = tokio::sync::watch::channel(false);
    let mut bg_tasks = Vec::new();
    if durability.usage_events.redpanda_enabled() {
        let mut consumer = mazbri_billing::UsageEventConsumer::new(
            durability.usage_events.clone(),
            (**db).clone(),
        )
        .with_dedup_retention_days(durability.dedup_retention_days);
        if let Some(publisher) = charge_publisher {
            consumer = consumer.with_charge_publisher(publisher.clone());
        }
        bg_tasks.push(consumer.spawn(bg_shutdown_rx.clone()));
    } else {
        info!("Usage event consumer disabled (usage_events.sink != redpanda)");
    }
    if durability.reconcile.enabled {
        let mut job =
            mazbri_billing::ReconcileJob::new(durability.reconcile.clone(), (**db).clone())
                .map_err(|e| anyhow::anyhow!(e))?
                .with_dedup_retention_days(durability.dedup_retention_days);
        if let Some(publisher) = charge_publisher {
            job = job.with_heal_publisher(Arc::new(publisher.clone()));
        }
        bg_tasks.push(job.spawn(bg_shutdown_rx.clone()));
    } else {
        info!("Billing reconcile job disabled");
    }
    if durability.pipeline_health.enabled {
        bg_tasks.push(
            mazbri_billing::PipelineHealthJob::new(
                durability.pipeline_health.clone(),
                (**db).clone(),
            )
            .spawn(bg_shutdown_rx),
        );
    } else {
        info!("Billing pipeline health job disabled");
    }
    Ok((bg_shutdown_tx, bg_tasks))
}
