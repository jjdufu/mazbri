//! Bounded asynchronous payload archive producer (`mazbri-gateway` -> Redpanda `Compression::Lz4`).
//!
//! Enforces strict item (`max_queue_items`) and byte (`max_queue_bytes`) quotas with non-blocking
//! `try_enqueue`, flushes batches BEFORE exceeding `batch_max_items` or `batch_max_bytes` (2 MiB),
//! and drains pending records cleanly during graceful shutdown.

use super::metrics::PAYLOAD_ARCHIVE_DROPPED_TOTAL;
use crate::config::GatewayArchiveConfig;
use async_trait::async_trait;
use chrono::Utc;
use mazbri_payload_vault::PayloadArchiveEvent;
use rskafka::client::partition::{Compression, PartitionClient, UnknownTopicHandling};
use rskafka::client::{ClientBuilder, Credentials, SaslConfig};
use rskafka::record::Record;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

const MIN_RECONNECT_BACKOFF: Duration = Duration::from_millis(200);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
const PRODUCE_TIMEOUT: Duration = Duration::from_secs(5);

/// Stable FNV-1a partition hash matching `mazbri-cbpro-ext-service/src/archive_consumer.rs`.
#[must_use]
pub fn partition_for(key: &[u8], partitions: i32) -> i32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in key {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let n = u32::try_from(partitions.max(1)).unwrap_or(1);
    i32::try_from(h % n).unwrap_or(0)
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedArchiveItem {
    partition_key: String,
    payload_bytes: Vec<u8>,
    byte_len: usize,
}

#[derive(Clone)]
pub struct PayloadArchiveProducer {
    tx: mpsc::Sender<QueuedArchiveItem>,
    queued_bytes: Arc<AtomicUsize>,
    max_queue_bytes: usize,
}

impl PayloadArchiveProducer {
    #[must_use]
    pub fn spawn(cfg: GatewayArchiveConfig) -> (Self, PayloadArchiveWorkerHandle) {
        let sink: Arc<dyn ArchiveBatchSink> = Arc::new(RedpandaArchiveSink::new(cfg.clone()));
        Self::spawn_with_sink(cfg, sink)
    }

    pub(crate) fn spawn_with_sink(
        cfg: GatewayArchiveConfig,
        sink: Arc<dyn ArchiveBatchSink>,
    ) -> (Self, PayloadArchiveWorkerHandle) {
        let max_queue_items = cfg.max_queue_items.max(1);
        let max_queue_bytes = cfg.max_queue_bytes.max(1024);
        let (tx, rx) = mpsc::channel(max_queue_items);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let worker_queued_bytes = Arc::clone(&queued_bytes);
        let join_handle = tokio::spawn(run_archive_worker(
            rx,
            worker_queued_bytes,
            cfg,
            sink,
            shutdown_rx,
        ));
        (
            Self {
                tx,
                queued_bytes,
                max_queue_bytes,
            },
            PayloadArchiveWorkerHandle {
                shutdown_tx,
                join_handle: Some(join_handle),
            },
        )
    }

    /// Non-blocking enqueue bounded by both item count and byte quota.
    /// Increments `mazbri_gateway_payload_archive_dropped_total` and returns `false` on drop.
    pub fn try_enqueue(&self, event: &PayloadArchiveEvent) -> bool {
        let partition_key = event.partition_key().to_string();
        let Ok(payload_bytes) = serde_json::to_vec(event) else {
            PAYLOAD_ARCHIVE_DROPPED_TOTAL.inc();
            return false;
        };
        let byte_len = payload_bytes.len().saturating_add(partition_key.len());
        if !self.reserve_bytes(byte_len) {
            PAYLOAD_ARCHIVE_DROPPED_TOTAL.inc();
            return false;
        }
        let item = QueuedArchiveItem {
            partition_key,
            payload_bytes,
            byte_len,
        };
        match self.tx.try_send(item) {
            Ok(()) => true,
            Err(
                mpsc::error::TrySendError::Full(rejected)
                | mpsc::error::TrySendError::Closed(rejected),
            ) => {
                self.queued_bytes
                    .fetch_sub(rejected.byte_len, Ordering::AcqRel);
                PAYLOAD_ARCHIVE_DROPPED_TOTAL.inc();
                false
            }
        }
    }

    fn reserve_bytes(&self, byte_len: usize) -> bool {
        self.queued_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let next = current.checked_add(byte_len)?;
                (next <= self.max_queue_bytes).then_some(next)
            })
            .is_ok()
    }
}

pub struct PayloadArchiveWorkerHandle {
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl PayloadArchiveWorkerHandle {
    pub async fn shutdown_and_drain(mut self, timeout: Duration) {
        let _ = self.shutdown_tx.send(true);
        let Some(handle) = self.join_handle.take() else {
            return;
        };
        match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(())) => info!("PayloadArchiveProducer drained cleanly"),
            Ok(Err(err)) => warn!(error = %err, "PayloadArchiveProducer worker task panicked"),
            Err(_) => warn!(
                timeout_ms = mazbri_core::num::millis_u64(timeout),
                "PayloadArchiveProducer shutdown drain timed out"
            ),
        }
    }
}

#[async_trait]
pub(crate) trait ArchiveBatchSink: Send + Sync {
    async fn send_batch(&self, batch: Vec<QueuedArchiveItem>) -> Result<(), String>;
}

struct RedpandaArchiveSink {
    cfg: GatewayArchiveConfig,
    clients: tokio::sync::Mutex<Option<Vec<Arc<PartitionClient>>>>,
    backoff: tokio::sync::Mutex<(Duration, Option<Instant>)>,
}

impl RedpandaArchiveSink {
    fn new(cfg: GatewayArchiveConfig) -> Self {
        Self {
            cfg,
            clients: tokio::sync::Mutex::new(None),
            backoff: tokio::sync::Mutex::new((MIN_RECONNECT_BACKOFF, None)),
        }
    }

    fn sasl(&self) -> Option<SaslConfig> {
        let creds = || Credentials::new(self.cfg.username.clone(), self.cfg.password.clone());
        match self.cfg.sasl_mechanism.trim().to_ascii_uppercase().as_str() {
            "SCRAM-SHA-256" => Some(SaslConfig::ScramSha256(creds())),
            "SCRAM-SHA-512" => Some(SaslConfig::ScramSha512(creds())),
            "PLAIN" => Some(SaslConfig::Plain(creds())),
            _ => None,
        }
    }

    async fn ensure_clients(&self) -> Result<Vec<Arc<PartitionClient>>, String> {
        {
            let guard = self.clients.lock().await;
            if let Some(ref existing) = *guard {
                return Ok(existing.clone());
            }
        }
        {
            let guard = self.backoff.lock().await;
            if let Some(next_try) = guard.1
                && Instant::now() < next_try
            {
                return Err("archive broker reconnect backoff active".into());
            }
        }

        match self.connect_partitions().await {
            Ok(pcs) => {
                *self.clients.lock().await = Some(pcs.clone());
                *self.backoff.lock().await = (MIN_RECONNECT_BACKOFF, None);
                info!(
                    topic = %self.cfg.topic,
                    partitions = pcs.len(),
                    "PayloadArchiveProducer connected to Redpanda"
                );
                Ok(pcs)
            }
            Err(err) => {
                let mut b = self.backoff.lock().await;
                let delay = b.0;
                b.1 = Some(Instant::now() + delay);
                b.0 = (delay * 2).min(MAX_RECONNECT_BACKOFF);
                Err(err)
            }
        }
    }

    async fn invalidate_clients(&self) {
        *self.clients.lock().await = None;
        let mut b = self.backoff.lock().await;
        let delay = b.0;
        b.1 = Some(Instant::now() + delay);
        b.0 = (delay * 2).min(MAX_RECONNECT_BACKOFF);
    }

    async fn connect_partitions(&self) -> Result<Vec<Arc<PartitionClient>>, String> {
        let mut builder = ClientBuilder::new(self.cfg.brokers.clone())
            .client_id("mazbri-gateway-payload-archive");
        if let Some(sasl) = self.sasl() {
            builder = builder.sasl_config(sasl);
        }
        let client = tokio::time::timeout(PRODUCE_TIMEOUT, builder.build())
            .await
            .map_err(|_| "connect archive broker timeout".to_string())?
            .map_err(|e| format!("connect archive broker failed: {e}"))?;

        let topics = tokio::time::timeout(PRODUCE_TIMEOUT, client.list_topics())
            .await
            .map_err(|_| "list_topics timeout".to_string())?
            .map_err(|e| format!("list_topics failed: {e}"))?;

        let broker_partitions = topics
            .into_iter()
            .find(|t| t.name == self.cfg.topic)
            .map_or(0, |t| t.partitions.len());
        let partition_count = if broker_partitions > 0 {
            i32::try_from(broker_partitions).unwrap_or(self.cfg.partitions.max(1))
        } else {
            self.cfg.partitions.max(1)
        };

        let mut pcs = Vec::with_capacity(usize::try_from(partition_count).unwrap_or(1));
        for p in 0..partition_count {
            let pc = tokio::time::timeout(
                PRODUCE_TIMEOUT,
                client.partition_client(self.cfg.topic.clone(), p, UnknownTopicHandling::Error),
            )
            .await
            .map_err(|_| format!("archive partition {p} client timeout"))?
            .map_err(|e| format!("archive partition {p} client failed: {e}"))?;
            pcs.push(Arc::new(pc));
        }
        Ok(pcs)
    }
}

#[async_trait]
impl ArchiveBatchSink for RedpandaArchiveSink {
    async fn send_batch(&self, batch: Vec<QueuedArchiveItem>) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let pcs = self.ensure_clients().await?;
        let part_count = i32::try_from(pcs.len()).unwrap_or(1).max(1);
        let now = Utc::now();
        let mut by_partition: BTreeMap<usize, Vec<Record>> = BTreeMap::new();
        for item in batch {
            let part = usize::try_from(partition_for(item.partition_key.as_bytes(), part_count))
                .unwrap_or(0);
            by_partition.entry(part).or_default().push(Record {
                key: Some(item.partition_key.into_bytes()),
                value: Some(item.payload_bytes),
                headers: BTreeMap::new(),
                timestamp: now,
            });
        }
        for (part, records) in by_partition {
            let Some(pc) = pcs.get(part) else {
                continue;
            };
            let res = tokio::time::timeout(PRODUCE_TIMEOUT, pc.produce(records, Compression::Lz4))
                .await
                .map_err(|_| format!("archive produce timeout on partition {part}"))
                .and_then(|r| {
                    r.map_err(|e| format!("archive produce failed on partition {part}: {e}"))
                });
            if let Err(err) = res {
                self.invalidate_clients().await;
                return Err(err);
            }
        }
        Ok(())
    }
}

/// Accumulates items and flushes BEFORE adding an item that would exceed `max_items` or `max_bytes`.
struct BatchBuffer {
    items: Vec<QueuedArchiveItem>,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
}

impl BatchBuffer {
    fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            items: Vec::with_capacity(max_items.min(256)),
            bytes: 0,
            max_items: max_items.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    fn would_exceed(&self, next: &QueuedArchiveItem) -> bool {
        !self.items.is_empty()
            && (self.items.len() >= self.max_items
                || self.bytes.saturating_add(next.byte_len) > self.max_bytes)
    }

    fn push(&mut self, item: QueuedArchiveItem) {
        self.bytes = self.bytes.saturating_add(item.byte_len);
        self.items.push(item);
    }

    fn take_batch(&mut self) -> Vec<QueuedArchiveItem> {
        self.bytes = 0;
        std::mem::take(&mut self.items)
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

async fn flush_buffer(buf: &mut BatchBuffer, sink: &dyn ArchiveBatchSink) {
    if buf.is_empty() {
        return;
    }
    let batch = buf.take_batch();
    let count = batch.len();
    if let Err(err) = sink.send_batch(batch).await {
        PAYLOAD_ARCHIVE_DROPPED_TOTAL.inc_by(u64::try_from(count).unwrap_or(u64::MAX));
        warn!(
            dropped = count,
            error = %err,
            "Failed to produce payload archive batch to Redpanda"
        );
    } else {
        debug!(count, "Produced payload archive batch to Redpanda");
    }
}

async fn push_with_preemptive_flush(
    buf: &mut BatchBuffer,
    item: QueuedArchiveItem,
    sink: &dyn ArchiveBatchSink,
) {
    if buf.would_exceed(&item) {
        flush_buffer(buf, sink).await;
    }
    buf.push(item);
}

async fn run_archive_worker(
    mut rx: mpsc::Receiver<QueuedArchiveItem>,
    queued_bytes: Arc<AtomicUsize>,
    cfg: GatewayArchiveConfig,
    sink: Arc<dyn ArchiveBatchSink>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut buf = BatchBuffer::new(cfg.batch_max_items, cfg.batch_max_bytes);
    let mut ticker = tokio::time::interval(Duration::from_millis(cfg.linger_ms.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some(item) => {
                        queued_bytes.fetch_sub(item.byte_len, Ordering::AcqRel);
                        push_with_preemptive_flush(&mut buf, item, sink.as_ref()).await;
                        while let Ok(next) = rx.try_recv() {
                            queued_bytes.fetch_sub(next.byte_len, Ordering::AcqRel);
                            push_with_preemptive_flush(&mut buf, next, sink.as_ref()).await;
                        }
                    }
                    None => break,
                }
            }
            _ = ticker.tick() => {
                flush_buffer(&mut buf, sink.as_ref()).await;
            }
        }
    }

    // Drain everything remaining in the channel before returning.
    rx.close();
    while let Some(item) = rx.recv().await {
        queued_bytes.fetch_sub(item.byte_len, Ordering::AcqRel);
        push_with_preemptive_flush(&mut buf, item, sink.as_ref()).await;
    }
    flush_buffer(&mut buf, sink.as_ref()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_payload_vault::SnapshotCaptureSpec;
    use mazbri_payload_vault::VaultEncryptionMode;
    use std::sync::Mutex;

    struct MockSink {
        batches: Arc<Mutex<Vec<Vec<QueuedArchiveItem>>>>,
    }

    #[async_trait]
    impl ArchiveBatchSink for MockSink {
        async fn send_batch(&self, batch: Vec<QueuedArchiveItem>) -> Result<(), String> {
            self.batches.lock().unwrap().push(batch);
            Ok(())
        }
    }

    fn test_cfg(max_queue_items: usize, max_queue_bytes: usize) -> GatewayArchiveConfig {
        GatewayArchiveConfig {
            brokers: vec!["127.0.0.1:9092".to_string()],
            topic: "mazbri-payload-archive".to_string(),
            partitions: 6,
            sasl_mechanism: String::new(),
            username: String::new(),
            password: String::new(),
            max_queue_items,
            max_queue_bytes,
            batch_max_items: 2,
            batch_max_bytes: 2048,
            linger_ms: 20,
        }
    }

    fn sample_event(body_len: usize) -> PayloadArchiveEvent {
        PayloadArchiveEvent::SnapshotOnly {
            snapshot: SnapshotCaptureSpec {
                scope_key: "t-1".to_string(),
                product_id: "8000000001".to_string(),
                biz_fingerprint: "a".repeat(64),
                vault_encryption: VaultEncryptionMode::TenantSealed,
                cacheable_biz_rule: None,
                pdf_cache_url_jsonpath: None,
                base_ttl_secs: 300,
                status_code: 200,
                response_ct: "application/json".to_string(),
                response_sha256: "b".repeat(64),
                request_id: "req-1".to_string(),
                upstream_at_unix_ms: 100,
                expires_at_unix_ms: 400,
            },
            response_body: vec![b'x'; body_len],
        }
    }

    #[tokio::test]
    async fn bounded_byte_quota_drops_excess_and_shutdown_drains_all_batches() {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new(MockSink {
            batches: Arc::clone(&batches),
        });
        let (producer, handle) = PayloadArchiveProducer::spawn_with_sink(test_cfg(64, 4096), sink);

        let before_drops = PAYLOAD_ARCHIVE_DROPPED_TOTAL.get();
        let ev_ok = sample_event(200);
        assert!(producer.try_enqueue(&ev_ok));
        assert!(producer.try_enqueue(&ev_ok));
        assert!(producer.try_enqueue(&ev_ok));

        // Oversized event exceeds max_queue_bytes=4096 -> dropped & metric incremented.
        let ev_too_big = sample_event(2500);
        assert!(!producer.try_enqueue(&ev_too_big));
        assert_eq!(PAYLOAD_ARCHIVE_DROPPED_TOTAL.get(), before_drops + 1);

        handle.shutdown_and_drain(Duration::from_secs(2)).await;
        let recorded = batches.lock().unwrap();
        let total_items: usize = recorded.iter().map(Vec::len).sum();
        assert_eq!(total_items, 3);
        assert!(
            recorded.iter().all(|b| b.len() <= 2),
            "batch_max_items=2 must split before exceeding"
        );
    }
}
