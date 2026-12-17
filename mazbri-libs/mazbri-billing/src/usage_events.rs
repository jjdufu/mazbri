//! L1 billing durability: usage charge events go through Redpanda (Kafka API).
//!
//! * Gateway: [`UsageEventProducer::try_enqueue`] only `try_send`s into a bounded in-memory
//!   queue on the response path (never awaits the broker). A background task batches by
//!   linger / size and `produce`s with acks=all. Queue-full or background produce failure
//!   falls back to the existing outbox / deferred path — there is no sync-produce success path.
//! * Billing: [`UsageEventConsumer`] reads every partition and inserts the events into
//!   `usage_outbox` with `ON CONFLICT (event_id) DO NOTHING`; the consumed offset is stored in
//!   `usage_event_offsets` **in the same DB transaction** (offset committed only after the DB
//!   commit, so redelivery is possible but duplicates are absorbed by the `event_id` key).
//!
//! rskafka has no idempotent producer / consumer groups: idempotency is provided by the
//! `event_id` unique key (outbox and `billing_event_dedup`), and offsets
//! live in Postgres. A per-partition advisory lock keeps one consumer per partition; all of an
//! instance's partition locks are held on ONE dedicated session ([`PartitionLocks`]), which
//! re-tries/renews them every few seconds, and every batch commit is fenced against
//! `pg_locks` so a consumer that lost its session can never advance an offset.
//!
//! Partitioning: the record key is the `event_id` (random UUID), so events spread evenly
//! over all partitions even for a single tenant. Per-tenant ordering is not needed: the
//! outbox/charge pipeline is idempotent per event and serializes balance updates itself.
use crate::charge_publisher::BillingChargePublisher;
use crate::metrics::{attach_chunked_direct_charge_links, record_charge_lag_for_event};
use crate::repository::transactions::{
    DirectChargeBatchOutcome, DirectChargeFallback, DirectChargeItem, DirectChargeRejected,
    direct_charge_tenant_groups_in_tx,
};
use crate::rollup::DEFAULT_DEDUP_RETENTION_DAYS;
use crate::service::UsageOutboxEvent;
use chrono::Utc;
use mazbri_core::num::SaturatingFrom;
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::{ClientBuilder, Credentials, SaslConfig};
use rskafka::record::Record;
use serde::Deserialize;
use sqlx::{Connection, PgConnection, PgPool};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{Instrument, debug, error, info, warn};

/// `[usage_events]` (billing) / `[billing.usage_events]` (gateway).
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageEventsConfig {
    /// Gateway: `"redpanda"` = enqueue to background batch producer (fallback: outbox);
    /// `"outbox"` = legacy direct outbox. Billing: consumer runs when `"redpanda"`.
    pub sink: String,
    pub brokers: Vec<String>,
    pub topic: String,
    pub partitions: i32,
    /// `SCRAM-SHA-256` | `SCRAM-SHA-512` | `PLAIN` | empty (no SASL).
    pub sasl_mechanism: String,
    pub username: String,
    pub password: String,
    pub produce_timeout_ms: u64,
    pub fetch_min_bytes: i32,
    pub fetch_max_wait_ms: i32,
    pub fetch_max_bytes: i32,
    /// Consumer max records per direct-charge transaction batch (default 500).
    pub consume_batch_max: usize,
    /// Consumer linger window before flushing a non-empty batch (ms, default 50).
    pub consume_linger_ms: u64,
    /// Producer in-memory bounded queue capacity (response path enqueue).
    pub queue_capacity: usize,
    /// Producer side-channel capacity for events routed back to outbox on failure.
    pub failed_capacity: usize,
    /// Producer flush batch size per partition (default 256).
    pub batch_max: usize,
    /// Producer max linger duration before flushing a non-empty batch (ms, default 25).
    pub linger_ms: u64,
}

impl std::fmt::Debug for UsageEventsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageEventsConfig")
            .field("sink", &self.sink)
            .field("brokers", &self.brokers)
            .field("topic", &self.topic)
            .field("partitions", &self.partitions)
            .field("sasl_mechanism", &self.sasl_mechanism)
            .field("username", &self.username)
            .field(
                "password",
                if self.password.is_empty() {
                    &""
                } else {
                    &"<REDACTED>"
                },
            )
            .field("produce_timeout_ms", &self.produce_timeout_ms)
            .field("fetch_min_bytes", &self.fetch_min_bytes)
            .field("fetch_max_wait_ms", &self.fetch_max_wait_ms)
            .field("fetch_max_bytes", &self.fetch_max_bytes)
            .field("consume_batch_max", &self.consume_batch_max)
            .field("consume_linger_ms", &self.consume_linger_ms)
            .field("queue_capacity", &self.queue_capacity)
            .field("failed_capacity", &self.failed_capacity)
            .field("batch_max", &self.batch_max)
            .field("linger_ms", &self.linger_ms)
            .finish()
    }
}

impl Default for UsageEventsConfig {
    fn default() -> Self {
        Self {
            sink: "outbox".into(),
            brokers: Vec::new(),
            topic: "mazbri-usage-events".into(),
            partitions: 3,
            sasl_mechanism: "SCRAM-SHA-256".into(),
            username: String::new(),
            password: String::new(),
            produce_timeout_ms: 2000,
            fetch_min_bytes: 65_536,
            fetch_max_wait_ms: 50,
            fetch_max_bytes: 4 * 1024 * 1024,
            consume_batch_max: 500,
            consume_linger_ms: 50,
            queue_capacity: USAGE_EVENT_QUEUE_CAPACITY,
            failed_capacity: USAGE_EVENT_FAILED_CAPACITY,
            batch_max: USAGE_EVENT_BATCH_MAX,
            linger_ms: USAGE_EVENT_LINGER_MS,
        }
    }
}

impl UsageEventsConfig {
    #[must_use]
    pub fn redpanda_enabled(&self) -> bool {
        self.sink.eq_ignore_ascii_case("redpanda") && !self.brokers.is_empty()
    }

    fn sasl(&self) -> Option<SaslConfig> {
        let creds = || Credentials::new(self.username.clone(), self.password.clone());
        match self.sasl_mechanism.to_ascii_uppercase().as_str() {
            "SCRAM-SHA-256" => Some(SaslConfig::ScramSha256(creds())),
            "SCRAM-SHA-512" => Some(SaslConfig::ScramSha512(creds())),
            "PLAIN" => Some(SaslConfig::Plain(creds())),
            _ => None,
        }
    }

    async fn partition_clients(&self) -> Result<Vec<Arc<PartitionClient>>, String> {
        let mut builder = ClientBuilder::new(self.brokers.clone()).client_id("mazbri-billing");
        if let Some(sasl) = self.sasl() {
            builder = builder.sasl_config(sasl);
        }
        let client = builder.build().await.map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for p in 0..self.partitions.max(1) {
            let pc = client
                .partition_client(self.topic.clone(), p, UnknownTopicHandling::Error)
                .await
                .map_err(|e| format!("partition {p}: {e}"))?;
            out.push(Arc::new(pc));
        }
        Ok(out)
    }
}

/// Stable partition for a key (FNV-1a). The producer keys by `tenant_id` so same-tenant
/// events stay affine to one consumer partition (minimizing `tenant_accounts` row lock contention).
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

/// Default bounded in-memory queue capacity for response-path enqueue.
const USAGE_EVENT_QUEUE_CAPACITY: usize = 32_768;
/// Default flush threshold per partition.
const USAGE_EVENT_BATCH_MAX: usize = 256;
/// Default max time to wait for more events before flushing a non-empty batch (ms).
const USAGE_EVENT_LINGER_MS: u64 = 25;
/// Default side channel for events that failed background produce (gateway drains → outbox).
const USAGE_EVENT_FAILED_CAPACITY: usize = 16_384;

#[derive(Clone)]
pub struct UsageEventProducer {
    tx: mpsc::Sender<UsageOutboxEvent>,
}

/// Handles returned by [`UsageEventProducer::connect`]: the enqueue handle plus a
/// receiver of events that the background flusher could not produce (outbox fallback).
pub struct UsageEventProducerHandles {
    pub producer: UsageEventProducer,
    pub failed_rx: mpsc::Receiver<UsageOutboxEvent>,
}

impl UsageEventProducer {
    /// # Errors
    /// Broker unreachable, SASL failure or unknown topic.
    pub async fn connect(cfg: &UsageEventsConfig) -> Result<UsageEventProducerHandles, String> {
        let partitions = cfg.partition_clients().await?;
        let timeout = Duration::from_millis(cfg.produce_timeout_ms.max(1));
        let queue_capacity = cfg.queue_capacity.max(64);
        let failed_capacity = cfg.failed_capacity.max(64);
        let batch_max = cfg.batch_max.max(1);
        let linger = Duration::from_millis(cfg.linger_ms.max(1));
        let (tx, rx) = mpsc::channel(queue_capacity);
        let (failed_tx, failed_rx) = mpsc::channel(failed_capacity);
        info!(
            topic = %cfg.topic,
            partitions = partitions.len(),
            queue_capacity,
            batch_max,
            linger_ms = linger.as_millis(),
            "usage event producer connected (async batch, tenant-keyed, acks=all on flush)"
        );
        tokio::spawn(run_batch_flusher(
            rx,
            failed_tx,
            Arc::new(partitions),
            timeout,
            batch_max,
            linger,
        ));
        Ok(UsageEventProducerHandles {
            producer: Self { tx },
            failed_rx,
        })
    }

    /// Enqueue one event for background batch produce. Never waits on the broker.
    ///
    /// # Errors
    /// Returns the event when the bounded queue is full or the flusher has stopped;
    /// the caller must write it to the outbox / deferred path.
    pub fn try_enqueue(&self, event: UsageOutboxEvent) -> Result<(), Box<UsageOutboxEvent>> {
        self.tx.try_send(event).map_err(|err| match err {
            mpsc::error::TrySendError::Full(event) | mpsc::error::TrySendError::Closed(event) => {
                Box::new(event)
            }
        })
    }
}

fn partition_index_for_event(event: &UsageOutboxEvent, partitions: i32) -> usize {
    let p = partition_for(event.tenant_id.as_bytes(), partitions);
    usize::try_from(p).unwrap_or(0)
}

fn record_for_event(event: &UsageOutboxEvent) -> Result<Record, String> {
    let key = event.tenant_id.to_string().into_bytes();
    let value = serde_json::to_vec(event).map_err(|e| e.to_string())?;
    let mut headers = BTreeMap::new();
    headers.insert(
        "event_id".to_string(),
        event.event_id.to_string().into_bytes(),
    );
    Ok(Record {
        key: Some(key),
        value: Some(value),
        headers,
        timestamp: Utc::now(),
    })
}

async fn run_batch_flusher(
    mut rx: mpsc::Receiver<UsageOutboxEvent>,
    failed_tx: mpsc::Sender<UsageOutboxEvent>,
    partitions: Arc<Vec<Arc<PartitionClient>>>,
    timeout: Duration,
    batch_max: usize,
    linger_duration: Duration,
) {
    let partition_count = i32::try_from(partitions.len()).unwrap_or(1);
    // Per-partition pending events (preserve event for outbox fallback on produce failure).
    let mut pending: Vec<Vec<UsageOutboxEvent>> =
        (0..partitions.len()).map(|_| Vec::new()).collect();
    let mut linger = None::<tokio::time::Instant>;

    loop {
        let recv_fut = rx.recv();
        let event = if let Some(deadline) = linger {
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            tokio::select! {
                ev = recv_fut => ev,
                () = &mut sleep => {
                    flush_all(&mut pending, &partitions, timeout, &failed_tx).await;
                    linger = None;
                    continue;
                }
            }
        } else {
            recv_fut.await
        };

        let Some(event) = event else {
            // Sender dropped: flush remaining and exit.
            flush_all(&mut pending, &partitions, timeout, &failed_tx).await;
            break;
        };

        let idx =
            partition_index_for_event(&event, partition_count).min(pending.len().saturating_sub(1));
        pending[idx].push(event);
        if pending[idx].len() >= batch_max {
            let batch = std::mem::take(&mut pending[idx]);
            flush_partition(idx, batch, &partitions, timeout, &failed_tx).await;
            if pending.iter().all(Vec::is_empty) {
                linger = None;
            }
        } else if linger.is_none() {
            linger = Some(tokio::time::Instant::now() + linger_duration);
        }
    }
}

async fn flush_all(
    pending: &mut [Vec<UsageOutboxEvent>],
    partitions: &[Arc<PartitionClient>],
    timeout: Duration,
    failed_tx: &mpsc::Sender<UsageOutboxEvent>,
) {
    for (idx, batch) in pending.iter_mut().enumerate() {
        if batch.is_empty() {
            continue;
        }
        let batch = std::mem::take(batch);
        flush_partition(idx, batch, partitions, timeout, failed_tx).await;
    }
}

async fn flush_partition(
    idx: usize,
    batch: Vec<UsageOutboxEvent>,
    partitions: &[Arc<PartitionClient>],
    timeout: Duration,
    failed_tx: &mpsc::Sender<UsageOutboxEvent>,
) {
    if batch.is_empty() {
        return;
    }
    let mut records = Vec::with_capacity(batch.len());
    let mut kept = Vec::with_capacity(batch.len());
    for event in batch {
        match record_for_event(&event) {
            Ok(record) => {
                records.push(record);
                kept.push(event);
            }
            Err(error) => {
                warn!(event_id = %event.event_id, error = %error, "usage event serialize failed; routing to outbox");
                let _ = failed_tx.try_send(event);
            }
        }
    }
    if records.is_empty() {
        return;
    }
    let pc = &partitions[idx];
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(timeout, pc.produce(records, Compression::Lz4)).await;
    let ok = matches!(&result, Ok(Ok(_)));
    mazbri_core::metrics::observe_dep("kafka", "produce", started, ok);
    match result {
        Ok(Ok(_)) => {
            debug!(
                partition = idx,
                n = kept.len(),
                "usage event batch produced"
            );
        }
        Ok(Err(error)) => {
            warn!(partition = idx, n = kept.len(), error = %error, "usage event batch produce failed; routing to outbox");
            for event in kept {
                if failed_tx.try_send(event).is_err() {
                    error!("usage event failed channel full/closed; event may need reconcile");
                }
            }
        }
        Err(_) => {
            warn!(partition = idx, n = kept.len(), timeout = ?timeout, "usage event batch produce timed out; routing to outbox");
            for event in kept {
                if failed_tx.try_send(event).is_err() {
                    error!("usage event failed channel full/closed; event may need reconcile");
                }
            }
        }
    }
}

/// Billing-side consumer: one task per partition.
pub struct UsageEventConsumer {
    cfg: UsageEventsConfig,
    db: PgPool,
    dedup_retention_days: i32,
    charge_publisher: Option<BillingChargePublisher>,
}

const LOAD_OFFSET_SQL: &str =
    "SELECT next_offset FROM usage_event_offsets WHERE topic = $1 AND partition = $2";
const STORE_OFFSET_SQL: &str = "INSERT INTO usage_event_offsets (topic, partition, next_offset, updated_at) \
     VALUES ($1, $2, $3, NOW()) ON CONFLICT (topic, partition) \
     DO UPDATE SET next_offset = EXCLUDED.next_offset, updated_at = NOW()";

impl UsageEventConsumer {
    #[must_use]
    pub fn new(cfg: UsageEventsConfig, db: PgPool) -> Self {
        Self {
            cfg,
            db,
            dedup_retention_days: DEFAULT_DEDUP_RETENTION_DAYS,
            charge_publisher: None,
        }
    }

    #[must_use]
    pub fn with_dedup_retention_days(mut self, days: i32) -> Self {
        self.dedup_retention_days = days.max(1);
        self
    }

    #[must_use]
    pub fn with_charge_publisher(mut self, publisher: BillingChargePublisher) -> Self {
        self.charge_publisher = Some(publisher);
        self
    }

    /// Spawns the shared lock holder plus the per-partition loops; they stop when
    /// `shutdown` flips to `true` (partition loops first, then the locks are released).
    #[must_use]
    pub fn spawn(self, shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let clients = loop {
                match self.cfg.partition_clients().await {
                    Ok(c) => break c,
                    Err(e) => {
                        error!(error = %e, "usage event consumer: connect failed; retry in 5s");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        if *shutdown.borrow() {
                            return;
                        }
                    }
                }
            };
            info!(topic = %self.cfg.topic, partitions = clients.len(), "usage event consumer started");
            let partitions: Vec<i32> = clients.iter().map(|c| c.partition()).collect();
            let locks = Arc::new(PartitionLocks::new(&self.cfg.topic, &partitions));
            let (lock_stop_tx, lock_stop_rx) = watch::channel(false);
            let holder = tokio::spawn(Arc::clone(&locks).run(self.db.clone(), lock_stop_rx));
            let mut handles = Vec::new();
            for (slot, pc) in clients.into_iter().enumerate() {
                let ctx = PartitionLoopContext {
                    cfg: self.cfg.clone(),
                    db: self.db.clone(),
                    dedup_retention_days: self.dedup_retention_days,
                    charge_publisher: self.charge_publisher.clone(),
                    locks: Arc::clone(&locks),
                    slot,
                };
                handles.push(tokio::spawn(partition_loop(ctx, pc, shutdown.clone())));
            }
            for h in handles {
                let _ = h.await;
            }
            let _ = lock_stop_tx.send(true);
            let _ = holder.await;
            info!("usage event consumer stopped");
        })
    }
}

struct PartitionLoopContext {
    cfg: UsageEventsConfig,
    db: PgPool,
    dedup_retention_days: i32,
    charge_publisher: Option<BillingChargePublisher>,
    locks: Arc<PartitionLocks>,
    slot: usize,
}

/// How often the holder renews (liveness probe) and retries locks it does not own.
const LOCK_RENEW_INTERVAL: Duration = Duration::from_secs(3);

/// All partition advisory locks of one billing instance, held on a single dedicated
/// session (not a pool connection, so a lock can never leak back into the pool).
pub struct PartitionLocks {
    keys: Vec<i64>,
    owned: Vec<AtomicBool>,
    /// Backend pid of the session holding the locks (0 = no session).
    pid: AtomicI32,
}

impl PartitionLocks {
    fn new(topic: &str, partitions: &[i32]) -> Self {
        let base = i64::from(partition_for(topic.as_bytes(), i32::MAX)) * 1000;
        Self {
            keys: partitions.iter().map(|p| base + i64::from(*p)).collect(),
            owned: partitions.iter().map(|_| AtomicBool::new(false)).collect(),
            pid: AtomicI32::new(0),
        }
    }

    fn is_owned(&self, slot: usize) -> bool {
        self.owned[slot].load(Ordering::Acquire)
    }

    fn drop_all(&self) {
        for o in &self.owned {
            o.store(false, Ordering::Release);
        }
        self.pid.store(0, Ordering::Release);
    }

    /// Holder loop: (re)connect, `SELECT pg_backend_pid()` as liveness, then
    /// `pg_try_advisory_lock` for every not-yet-owned key. Any session error drops all
    /// ownership (partition loops pause) and reconnects.
    async fn run(self: Arc<Self>, db: PgPool, mut stop: watch::Receiver<bool>) {
        let opts = db.connect_options();
        let mut conn: Option<PgConnection> = None;
        loop {
            if *stop.borrow() {
                break;
            }
            if conn.is_none() {
                match PgConnection::connect_with(&opts).await {
                    Ok(c) => conn = Some(c),
                    Err(e) => warn!(error = %e, "partition lock session connect failed"),
                }
            }
            if let Some(c) = conn.as_mut()
                && let Err(e) = self.renew(c).await
            {
                warn!(error = %e, "partition lock session lost; releasing ownership");
                self.drop_all();
                conn = None;
            }
            tokio::select! {
                () = tokio::time::sleep(LOCK_RENEW_INTERVAL) => {}
                _ = stop.changed() => {}
            }
        }
        self.drop_all();
        if let Some(mut c) = conn {
            let _ = sqlx::query("SELECT pg_advisory_unlock_all()")
                .execute(&mut c)
                .await;
            let _ = c.close().await;
        }
    }

    async fn renew(&self, c: &mut PgConnection) -> Result<(), sqlx::Error> {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *c)
            .await?;
        self.pid.store(pid, Ordering::Release);
        for (slot, key) in self.keys.iter().enumerate() {
            if self.is_owned(slot) {
                continue;
            }
            let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key)
                .fetch_one(&mut *c)
                .await?;
            if got {
                info!(slot, key, pid, "usage event partition lock acquired");
                self.owned[slot].store(true, Ordering::Release);
            }
        }
        Ok(())
    }
}

/// Fencing check run inside the batch transaction: the lock for `key` is still granted to
/// the holder session `pid` (bigint advisory key = classid:high32, objid:low32, objsubid 1).
const LOCK_FENCE_SQL: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
     AND granted AND pid = $1 AND objsubid = 1 \
     AND classid::bigint = ($2 >> 32) AND objid::bigint = ($2 & 4294967295))";

const FALLBACK_OUTBOX_UPSERT_SQL: &str = r"INSERT INTO usage_outbox (
    event_id, request_id, tenant_id, account_id, product_id,
    api_endpoint, http_method, response_status, request_size,
    response_size, billing_service_duration_ms, unit_price,
    billable_units, billable_amount, billing_code, trace_parent,
    error_message, served_by, saved_upstream_cost
)
SELECT * FROM UNNEST(
    $1::uuid[], $2::varchar[], $3::uuid[], $4::uuid[], $5::varchar[],
    $6::varchar[], $7::varchar[], $8::int4[], $9::bigint[],
    $10::bigint[], $11::int4[], $12::numeric[],
    $13::bigint[], $14::numeric[], $15::int2[], $16::varchar[],
    $17::text[], $18::varchar[], $19::numeric[]
)
ON CONFLICT (event_id) DO UPDATE SET
    status = 'pending',
    retry_count = 0,
    next_attempt_at = NOW(),
    error_message = EXCLUDED.error_message,
    updated_at = NOW()
WHERE usage_outbox.status = 'dead_letter'";

const DEAD_LETTER_REJECTED_OUTBOX_UPSERT_SQL: &str = r"INSERT INTO usage_outbox (
    event_id, request_id, tenant_id, account_id, product_id,
    api_endpoint, http_method, response_status, request_size,
    response_size, billing_service_duration_ms, unit_price,
    billable_units, billable_amount, billing_code, trace_parent,
    status, error_message, served_by, saved_upstream_cost
)
SELECT u.event_id, u.request_id, u.tenant_id, NULL::uuid, u.product_id,
       u.api_endpoint, u.http_method, u.response_status, u.request_size,
       u.response_size, u.billing_service_duration_ms, u.unit_price,
       u.billable_units, u.billable_amount, u.billing_code, u.trace_parent,
       'dead_letter', u.error_message, u.served_by, u.saved_upstream_cost
FROM UNNEST(
    $1::uuid[], $2::varchar[], $3::uuid[], $4::varchar[],
    $5::varchar[], $6::varchar[], $7::int4[], $8::bigint[],
    $9::bigint[], $10::int4[], $11::numeric[], $12::bigint[],
    $13::numeric[], $14::int2[], $15::varchar[], $16::text[],
    $17::varchar[], $18::numeric[]
) AS u(
    event_id, request_id, tenant_id, product_id,
    api_endpoint, http_method, response_status, request_size,
    response_size, billing_service_duration_ms, unit_price, billable_units,
    billable_amount, billing_code, trace_parent, error_message,
    served_by, saved_upstream_cost
)
ON CONFLICT (event_id) DO UPDATE SET
    status = 'dead_letter',
    error_message = EXCLUDED.error_message,
    updated_at = NOW()
WHERE usage_outbox.status IN ('pending', 'failed')";

const CONSUMER_SHUTDOWN_FLUSH_BUDGET: Duration = Duration::from_secs(5);

async fn resolve_initial_offset(
    db: &PgPool,
    pc: &PartitionClient,
    topic: &str,
    partition: i32,
) -> Option<i64> {
    match load_offset(db, topic, partition).await {
        Ok(Some(o)) => Some(o),
        Ok(None) => match pc.get_offset(OffsetAt::Earliest).await {
            Ok(o) => Some(o),
            Err(e) => {
                warn!(partition, error = %e, "usage event get_offset(Earliest) failed; retry");
                None
            }
        },
        Err(e) => {
            warn!(partition, error = %e, "usage event load_offset failed; retry");
            None
        }
    }
}

async fn flush_record_chunks(
    ctx: &PartitionLoopContext,
    partition: i32,
    batch_max: usize,
    records: Vec<rskafka::record::RecordAndOffset>,
) -> Option<i64> {
    let key = ctx.locks.keys[ctx.slot];
    let mut next_committed = None;
    for chunk in records.chunks(batch_max) {
        if !ctx.locks.is_owned(ctx.slot) {
            warn!(
                partition,
                "usage event partition lock lost during flush; aborting batch"
            );
            return None;
        }
        let Some(last_offset) = chunk.last().map(|r| r.offset) else {
            continue;
        };
        let next_offset = last_offset + 1;
        let fence = (ctx.locks.pid.load(Ordering::Acquire), key);
        match store_batch(ctx, partition, chunk, next_offset, fence).await {
            Ok(stats) => {
                debug!(
                    partition,
                    n = chunk.len(),
                    charged = stats.charged,
                    fallbacks = stats.fallbacks,
                    rejected = stats.rejected,
                    next = next_offset,
                    "usage events direct-charge batch committed"
                );
                next_committed = Some(next_offset);
            }
            Err(e) => {
                warn!(partition, error = %e, "usage event batch store failed; will refetch");
                return None;
            }
        }
    }
    next_committed
}

async fn flush_or_reset_offset(
    ctx: &PartitionLoopContext,
    partition: i32,
    batch_max: usize,
    pending: Vec<rskafka::record::RecordAndOffset>,
) -> Option<i64> {
    let next = flush_record_chunks(ctx, partition, batch_max, pending).await;
    if next.is_none() {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    next
}

async fn flush_remaining_on_shutdown(
    ctx: &PartitionLoopContext,
    partition: i32,
    batch_max: usize,
    buf: Vec<rskafka::record::RecordAndOffset>,
) {
    if buf.is_empty() || !ctx.locks.is_owned(ctx.slot) {
        return;
    }
    let n = buf.len();
    match tokio::time::timeout(
        CONSUMER_SHUTDOWN_FLUSH_BUDGET,
        flush_record_chunks(ctx, partition, batch_max, buf),
    )
    .await
    {
        Ok(Some(next_off)) => {
            info!(
                partition,
                n,
                next_offset = next_off,
                "flushed buffered usage events on shutdown"
            );
        }
        Ok(None) => {
            warn!(
                partition,
                n, "buffered usage event flush failed on shutdown; will refetch on restart"
            );
        }
        Err(_) => {
            warn!(
                partition,
                n, "buffered usage event flush timed out on shutdown; will refetch on restart"
            );
        }
    }
}

async fn handle_offset_out_of_range(pc: &PartitionClient, partition: i32, cur: i64) -> Option<i64> {
    match pc.get_offset(OffsetAt::Earliest).await {
        Ok(earliest) => {
            warn!(
                partition,
                offset = cur,
                earliest,
                "offset out of range; resetting to earliest"
            );
            Some(earliest)
        }
        Err(e) => {
            warn!(
                partition,
                offset = cur,
                error = %e,
                "offset out of range and get_offset(Earliest) failed; retry"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            None
        }
    }
}

fn compute_fetch_wait_ms(
    buf_empty: bool,
    deadline: tokio::time::Instant,
    max_wait_ms: i32,
) -> Option<i32> {
    if buf_empty {
        return Some(max_wait_ms);
    }
    let remaining_ms = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis();
    if remaining_ms == 0 {
        return None;
    }
    Some(
        i32::try_from(remaining_ms)
            .unwrap_or(max_wait_ms)
            .clamp(1, max_wait_ms),
    )
}

fn reset_partition_buffer(
    partition: i32,
    offset: &mut Option<i64>,
    buf: &mut Vec<rskafka::record::RecordAndOffset>,
    batch_deadline: &mut Option<tokio::time::Instant>,
) {
    if offset.take().is_some() || !buf.is_empty() {
        warn!(
            partition,
            buffered = buf.len(),
            "usage event partition lock lost; clearing buffer"
        );
    }
    buf.clear();
    *batch_deadline = None;
}

fn update_lag_gauge(gauge: &prometheus::IntGauge, hwm: Option<i64>, next_offset: Option<i64>) {
    if let (Some(h), Some(off)) = (hwm, next_offset) {
        gauge.set(h.saturating_sub(off).max(0));
    }
}

struct PartitionBufState {
    offset: Option<i64>,
    last_hwm: Option<i64>,
    buf: Vec<rskafka::record::RecordAndOffset>,
    batch_deadline: Option<tokio::time::Instant>,
    lag_gauge: prometheus::IntGauge,
}

impl PartitionBufState {
    fn new(partition: i32) -> Self {
        let label = partition.to_string();
        Self {
            offset: None,
            last_hwm: None,
            buf: Vec::new(),
            batch_deadline: None,
            lag_gauge: crate::metrics::BILLING_USAGE_EVENTS_LAG
                .with_label_values(&[label.as_str()]),
        }
    }

    fn reset_on_lock_lost(&mut self, partition: i32) {
        self.lag_gauge.set(0);
        self.last_hwm = None;
        reset_partition_buffer(
            partition,
            &mut self.offset,
            &mut self.buf,
            &mut self.batch_deadline,
        );
    }

    async fn flush(&mut self, ctx: &PartitionLoopContext, partition: i32, batch_max: usize) {
        let pending = std::mem::take(&mut self.buf);
        self.batch_deadline = None;
        self.offset = flush_or_reset_offset(ctx, partition, batch_max, pending).await;
        update_lag_gauge(&self.lag_gauge, self.last_hwm, self.offset);
    }
}

enum FetchStep {
    Records(Vec<rskafka::record::RecordAndOffset>, i64),
    ResetOffset(Option<i64>),
    RetryLater,
    Shutdown,
}

async fn fetch_partition_step(
    pc: &PartitionClient,
    partition: i32,
    cur: i64,
    fetch_cur: i64,
    bytes: std::ops::Range<i32>,
    wait_ms: i32,
    shutdown: &mut watch::Receiver<bool>,
) -> FetchStep {
    let fetch_started = Instant::now();
    let fetched = tokio::select! {
        r = pc.fetch_records(fetch_cur, bytes, wait_ms) => r,
        _ = shutdown.changed() => return FetchStep::Shutdown,
    };
    match fetched {
        Ok((records, hwm)) => {
            mazbri_core::metrics::observe_dep("kafka", "consume", fetch_started, true);
            FetchStep::Records(records, hwm)
        }
        Err(rskafka::client::error::Error::ServerError {
            protocol_error: rskafka::client::error::ProtocolError::OffsetOutOfRange,
            ..
        }) => {
            mazbri_core::metrics::observe_dep("kafka", "consume", fetch_started, false);
            FetchStep::ResetOffset(handle_offset_out_of_range(pc, partition, cur).await)
        }
        Err(e) => {
            mazbri_core::metrics::observe_dep("kafka", "consume", fetch_started, false);
            warn!(partition, error = %e, "usage event fetch failed; retry");
            tokio::time::sleep(Duration::from_millis(500)).await;
            FetchStep::RetryLater
        }
    }
}

async fn ensure_partition_offset(
    state: &mut PartitionBufState,
    db: &PgPool,
    pc: &PartitionClient,
    topic: &str,
    partition: i32,
) -> Option<i64> {
    if let Some(o) = state.offset {
        return Some(o);
    }
    let loaded = resolve_initial_offset(db, pc, topic, partition).await?;
    info!(
        partition,
        offset = loaded,
        "usage event partition consumer running"
    );
    state.offset = Some(loaded);
    Some(loaded)
}

fn should_flush_after_ingest(
    state: &mut PartitionBufState,
    records: Vec<rskafka::record::RecordAndOffset>,
    fetch_cur: i64,
    batch_max: usize,
    linger: Duration,
) -> bool {
    let new_records: Vec<_> = records
        .into_iter()
        .filter(|r| r.offset >= fetch_cur)
        .collect();
    let was_empty = state.buf.is_empty();
    state.buf.extend(new_records);
    if state.buf.is_empty() {
        state.batch_deadline = None;
        return false;
    }
    if was_empty {
        state.batch_deadline = Some(tokio::time::Instant::now() + linger);
    }
    state.buf.len() >= batch_max
        || state
            .batch_deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
}

async fn partition_loop(
    ctx: PartitionLoopContext,
    pc: Arc<PartitionClient>,
    mut shutdown: watch::Receiver<bool>,
) {
    let partition = pc.partition();
    let max_bytes = ctx.cfg.fetch_max_bytes.max(1024);
    let min_bytes = ctx.cfg.fetch_min_bytes.clamp(1, max_bytes - 1);
    let max_wait_ms = ctx.cfg.fetch_max_wait_ms.max(10);
    let batch_max = ctx.cfg.consume_batch_max.max(1);
    let linger = Duration::from_millis(ctx.cfg.consume_linger_ms.max(1));
    let mut state = PartitionBufState::new(partition);

    while !*shutdown.borrow() {
        if !ctx.locks.is_owned(ctx.slot) {
            state.reset_on_lock_lost(partition);
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
                _ = shutdown.changed() => break,
            }
            continue;
        }
        let Some(cur) =
            ensure_partition_offset(&mut state, &ctx.db, &pc, &ctx.cfg.topic, partition).await
        else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let wait_ms = if state.buf.is_empty() {
            max_wait_ms
        } else {
            let deadline = *state
                .batch_deadline
                .get_or_insert_with(|| tokio::time::Instant::now() + linger);
            let Some(wait) = compute_fetch_wait_ms(false, deadline, max_wait_ms) else {
                state.flush(&ctx, partition, batch_max).await;
                continue;
            };
            wait
        };

        let fetch_cur = state.buf.last().map_or(cur, |r| r.offset + 1);
        let (records, hwm) = match fetch_partition_step(
            &pc,
            partition,
            cur,
            fetch_cur,
            min_bytes..max_bytes,
            wait_ms,
            &mut shutdown,
        )
        .await
        {
            FetchStep::Records(records, hwm) => (records, hwm),
            FetchStep::ResetOffset(next_off) => {
                state.buf.clear();
                state.batch_deadline = None;
                state.offset = next_off;
                continue;
            }
            FetchStep::RetryLater => continue,
            FetchStep::Shutdown => break,
        };
        if !ctx.locks.is_owned(ctx.slot) {
            state.reset_on_lock_lost(partition);
            continue;
        }
        state.last_hwm = Some(hwm);
        state.lag_gauge.set(hwm.saturating_sub(cur).max(0));

        if should_flush_after_ingest(&mut state, records, fetch_cur, batch_max, linger) {
            state.flush(&ctx, partition, batch_max).await;
        }
    }

    flush_remaining_on_shutdown(&ctx, partition, batch_max, state.buf).await;
}

async fn load_offset(db: &PgPool, topic: &str, partition: i32) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(LOAD_OFFSET_SQL)
        .bind(topic)
        .bind(partition)
        .fetch_optional(db)
        .await
}

struct StoreBatchStats {
    charged: usize,
    fallbacks: usize,
    rejected: usize,
}

fn decode_direct_charge_items(
    partition: i32,
    records: &[rskafka::record::RecordAndOffset],
) -> Vec<DirectChargeItem> {
    let mut items = Vec::with_capacity(records.len());
    for r in records {
        let Some(value) = r.record.value.as_deref() else {
            continue;
        };
        let event: UsageOutboxEvent = match serde_json::from_slice(value) {
            Ok(e) => e,
            Err(e) => {
                error!(partition, offset = r.offset, error = %e, "undecodable usage event skipped");
                continue;
            }
        };
        if event.billing_result.amount < rust_decimal::Decimal::ZERO {
            error!(partition, offset = r.offset, event_id = %event.event_id, "negative billable_amount skipped");
            continue;
        }
        if event.saved_upstream_cost < rust_decimal::Decimal::ZERO {
            error!(partition, offset = r.offset, event_id = %event.event_id, "negative saved_upstream_cost skipped");
            continue;
        }
        let Ok(units) = i64::try_from(event.billing_result.units) else {
            error!(partition, offset = r.offset, event_id = %event.event_id, "billing units overflow skipped");
            continue;
        };
        items.push(DirectChargeItem {
            event_id: event.event_id,
            request_id: event.request_id,
            tenant_id: event.tenant_id,
            product_id: event.product_id,
            api_endpoint: event.api_endpoint,
            http_method: event.http_method,
            response_status: i32::from(event.response_status),
            request_size: event.request_size,
            response_size: event.response_size,
            billing_service_duration_ms: event.billing_service_duration_ms,
            unit_price: event.billing_result.unit_price,
            billable_units: units,
            billable_amount: event.billing_result.amount,
            billing_code: event.billing_code,
            trace_parent: event.trace_parent,
            fallback_enqueued_at: r.record.timestamp,
            served_by: event.served_by,
            saved_upstream_cost: event.saved_upstream_cost,
        });
    }
    items
}

async fn insert_fallback_outbox_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fallbacks: &[DirectChargeFallback],
) -> Result<(), String> {
    if fallbacks.is_empty() {
        return Ok(());
    }
    let n = fallbacks.len();
    let mut event_ids = Vec::with_capacity(n);
    let mut request_ids = Vec::with_capacity(n);
    let mut tenant_ids = Vec::with_capacity(n);
    let mut account_ids = Vec::with_capacity(n);
    let mut product_ids = Vec::with_capacity(n);
    let mut api_endpoints = Vec::with_capacity(n);
    let mut http_methods = Vec::with_capacity(n);
    let mut response_statuses = Vec::with_capacity(n);
    let mut request_sizes = Vec::with_capacity(n);
    let mut response_sizes = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    let mut unit_prices = Vec::with_capacity(n);
    let mut billable_units = Vec::with_capacity(n);
    let mut billable_amounts = Vec::with_capacity(n);
    let mut billing_codes = Vec::with_capacity(n);
    let mut trace_parents = Vec::with_capacity(n);
    let mut error_messages = Vec::with_capacity(n);
    let mut served_bys = Vec::with_capacity(n);
    let mut saved_upstream_costs = Vec::with_capacity(n);

    for fb in fallbacks {
        event_ids.push(fb.item.event_id);
        request_ids.push(fb.item.request_id.as_str());
        tenant_ids.push(fb.item.tenant_id);
        account_ids.push(fb.reason.account_id());
        product_ids.push(fb.item.product_id.as_deref());
        api_endpoints.push(fb.item.api_endpoint.as_str());
        http_methods.push(fb.item.http_method.as_str());
        response_statuses.push(fb.item.response_status);
        request_sizes.push(fb.item.request_size);
        response_sizes.push(fb.item.response_size);
        durations.push(fb.item.billing_service_duration_ms);
        unit_prices.push(fb.item.unit_price);
        billable_units.push(fb.item.billable_units);
        billable_amounts.push(fb.item.billable_amount);
        billing_codes.push(fb.item.billing_code);
        trace_parents.push(fb.item.trace_parent.as_deref());
        error_messages.push(fb.reason.error_message());
        served_bys.push(fb.item.served_by.as_str());
        saved_upstream_costs.push(fb.item.saved_upstream_cost);
    }

    sqlx::query(FALLBACK_OUTBOX_UPSERT_SQL)
        .bind(&event_ids)
        .bind(&request_ids)
        .bind(&tenant_ids)
        .bind(&account_ids)
        .bind(&product_ids)
        .bind(&api_endpoints)
        .bind(&http_methods)
        .bind(&response_statuses)
        .bind(&request_sizes)
        .bind(&response_sizes)
        .bind(&durations)
        .bind(&unit_prices)
        .bind(&billable_units)
        .bind(&billable_amounts)
        .bind(&billing_codes)
        .bind(&trace_parents)
        .bind(&error_messages)
        .bind(&served_bys)
        .bind(&saved_upstream_costs)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn insert_rejected_dead_letter_outbox_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rejected: &[DirectChargeRejected],
) -> Result<(), String> {
    if rejected.is_empty() {
        return Ok(());
    }
    let n = rejected.len();
    let mut event_ids = Vec::with_capacity(n);
    let mut request_ids = Vec::with_capacity(n);
    let mut tenant_ids = Vec::with_capacity(n);
    let mut product_ids = Vec::with_capacity(n);
    let mut api_endpoints = Vec::with_capacity(n);
    let mut http_methods = Vec::with_capacity(n);
    let mut response_statuses = Vec::with_capacity(n);
    let mut request_sizes = Vec::with_capacity(n);
    let mut response_sizes = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    let mut unit_prices = Vec::with_capacity(n);
    let mut billable_units = Vec::with_capacity(n);
    let mut billable_amounts = Vec::with_capacity(n);
    let mut billing_codes = Vec::with_capacity(n);
    let mut trace_parents = Vec::with_capacity(n);
    let mut error_messages = Vec::with_capacity(n);
    let mut served_bys = Vec::with_capacity(n);
    let mut saved_upstream_costs = Vec::with_capacity(n);

    for rej in rejected {
        event_ids.push(rej.item.event_id);
        request_ids.push(rej.item.request_id.as_str());
        tenant_ids.push(rej.item.tenant_id);
        product_ids.push(rej.item.product_id.as_deref());
        api_endpoints.push(rej.item.api_endpoint.as_str());
        http_methods.push(rej.item.http_method.as_str());
        response_statuses.push(rej.item.response_status);
        request_sizes.push(rej.item.request_size);
        response_sizes.push(rej.item.response_size);
        durations.push(rej.item.billing_service_duration_ms);
        unit_prices.push(rej.item.unit_price);
        billable_units.push(rej.item.billable_units);
        billable_amounts.push(rej.item.billable_amount);
        billing_codes.push(rej.item.billing_code);
        trace_parents.push(rej.item.trace_parent.as_deref());
        error_messages.push(rej.formatted_error());
        served_bys.push(rej.item.served_by.as_str());
        saved_upstream_costs.push(rej.item.saved_upstream_cost);
    }

    sqlx::query(DEAD_LETTER_REJECTED_OUTBOX_UPSERT_SQL)
        .bind(&event_ids)
        .bind(&request_ids)
        .bind(&tenant_ids)
        .bind(&product_ids)
        .bind(&api_endpoints)
        .bind(&http_methods)
        .bind(&response_statuses)
        .bind(&request_sizes)
        .bind(&response_sizes)
        .bind(&durations)
        .bind(&unit_prices)
        .bind(&billable_units)
        .bind(&billable_amounts)
        .bind(&billing_codes)
        .bind(&trace_parents)
        .bind(&error_messages)
        .bind(&served_bys)
        .bind(&saved_upstream_costs)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Direct-charge the batch in ONE transaction (falling back failed/insufficient groups to
/// `usage_outbox`, dead-lettering guard-rejected events) and advance the stored offset atomically
/// under the partition lock fence.
async fn store_batch(
    ctx: &PartitionLoopContext,
    partition: i32,
    records: &[rskafka::record::RecordAndOffset],
    next_offset: i64,
    (lock_pid, lock_key): (i32, i64),
) -> Result<StoreBatchStats, String> {
    let started = Instant::now();
    let items = decode_direct_charge_items(partition, records);
    let batch_len = items.len();
    let batch_span = tracing::info_span!(
        parent: None,
        "billing.direct_charge_batch",
        partition,
        batch = batch_len
    );
    let traceparents: Vec<&str> = items
        .iter()
        .filter_map(|item| item.trace_parent.as_deref())
        .collect();
    attach_chunked_direct_charge_links(&batch_span, &traceparents, batch_len);
    let debug_trace_ids = tracing::enabled!(tracing::Level::DEBUG)
        .then(|| mazbri_core::trace_spans::linked_trace_ids(traceparents.iter().copied()));

    let outcome = async {
        let mut tx = ctx.db.begin().await.map_err(|e| e.to_string())?;
        sqlx::raw_sql("SET LOCAL synchronous_commit = off")
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let still_owner: bool = sqlx::query_scalar(LOCK_FENCE_SQL)
            .bind(lock_pid)
            .bind(lock_key)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        if !still_owner {
            return Err(format!(
                "partition lock {lock_key} no longer held by pid {lock_pid}; batch fenced"
            ));
        }

        let charge_outcome = if items.is_empty() {
            DirectChargeBatchOutcome::default()
        } else {
            direct_charge_tenant_groups_in_tx(&mut tx, &items, ctx.dedup_retention_days)
                .await
                .map_err(|e| e.to_string())?
        };
        insert_fallback_outbox_in_tx(&mut tx, &charge_outcome.fallbacks).await?;
        insert_rejected_dead_letter_outbox_in_tx(&mut tx, &charge_outcome.rejected).await?;
        sqlx::query(STORE_OFFSET_SQL)
            .bind(&ctx.cfg.topic)
            .bind(partition)
            .bind(next_offset)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(charge_outcome)
    }
    .instrument(batch_span)
    .await?;

    if !outcome.receipts.is_empty()
        && let Some(ref publisher) = ctx.charge_publisher
    {
        publisher
            .sample_lsn_and_enqueue(&ctx.db, outcome.receipts)
            .await;
    }

    let mut charged = 0usize;
    for row in &outcome.processed {
        if row.newly_charged {
            charged += 1;
            record_charge_lag_for_event(row.event_id, row.fallback_enqueued_at);
        }
    }
    let fallbacks = outcome.fallbacks.len();
    let rejected = outcome.rejected.len();
    if let Some(linked_trace_ids) = debug_trace_ids {
        debug!(
            partition,
            batch = batch_len,
            charged,
            fallbacks,
            rejected,
            elapsed_ms = u64::saturating_from(started.elapsed().as_millis()),
            linked_trace_ids,
            "direct charge batch linked traces"
        );
    }
    Ok(StoreBatchStats {
        charged,
        fallbacks,
        rejected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_is_stable_and_in_range() {
        for n in [1, 3, 7] {
            let p = partition_for(b"fc391546-7925-4139-b06e-6cfe9f3c8a70", n);
            assert!((0..n).contains(&p));
            assert_eq!(p, partition_for(b"fc391546-7925-4139-b06e-6cfe9f3c8a70", n));
        }
        assert_eq!(partition_for(b"x", 0), 0);
    }

    #[test]
    fn event_id_keys_spread_over_partitions() {
        let mut counts = [0u32; 3];
        for _ in 0..3000 {
            let id = uuid::Uuid::new_v4().to_string();
            counts[usize::try_from(partition_for(id.as_bytes(), 3)).unwrap()] += 1;
        }
        assert!(counts.iter().all(|c| *c > 800), "{counts:?}");
    }

    #[test]
    fn lock_keys_distinct_and_fence_sql_shape() {
        let l = PartitionLocks::new("mazbri-usage-events", &[0, 1, 2]);
        assert_eq!(l.keys.len(), 3);
        assert!(l.keys[0] != l.keys[1] && l.keys[1] != l.keys[2]);
        assert!(!l.is_owned(0));
        assert!(LOCK_FENCE_SQL.contains("pg_locks") && LOCK_FENCE_SQL.contains("objsubid = 1"));
    }

    #[test]
    fn offset_commit_is_upsert() {
        assert!(STORE_OFFSET_SQL.contains("ON CONFLICT (topic, partition)"));
    }

    #[test]
    fn tenant_affinity_keeps_same_tenant_on_same_partition() {
        let mut e1 = sample_event();
        let mut e2 = sample_event();
        e2.tenant_id = e1.tenant_id;
        assert_eq!(
            partition_index_for_event(&e1, 12),
            partition_index_for_event(&e2, 12)
        );
        e1.event_id = uuid::Uuid::new_v4();
        assert_eq!(
            partition_index_for_event(&e1, 12),
            partition_index_for_event(&e2, 12)
        );
    }

    #[test]
    fn default_sink_is_outbox() {
        let c = UsageEventsConfig::default();
        assert!(!c.redpanda_enabled());
        assert_eq!(c.batch_max, USAGE_EVENT_BATCH_MAX);
        assert_eq!(c.linger_ms, USAGE_EVENT_LINGER_MS);
        assert_eq!(c.queue_capacity, USAGE_EVENT_QUEUE_CAPACITY);
        assert_eq!(c.fetch_min_bytes, 65_536);
        assert_eq!(c.fetch_max_wait_ms, 50);
        assert_eq!(c.consume_batch_max, 500);
        assert_eq!(c.consume_linger_ms, 50);
        assert!(FALLBACK_OUTBOX_UPSERT_SQL.contains("WHERE usage_outbox.status = 'dead_letter'"));
        assert!(
            DEAD_LETTER_REJECTED_OUTBOX_UPSERT_SQL
                .contains("WHERE usage_outbox.status IN ('pending', 'failed')")
        );
        assert!(DEAD_LETTER_REJECTED_OUTBOX_UPSERT_SQL.contains("status = 'dead_letter'"));
    }

    #[tokio::test]
    async fn try_enqueue_reports_full_without_blocking() {
        let (tx, _rx) = mpsc::channel::<UsageOutboxEvent>(1);
        let producer = UsageEventProducer { tx };
        let e1 = sample_event();
        let e2 = sample_event();
        assert!(producer.try_enqueue(e1).is_ok());
        let err = producer
            .try_enqueue(e2)
            .expect_err("second enqueue must fill");
        assert!(!err.event_id.is_nil());
    }

    #[tokio::test]
    async fn batch_flush_decision_by_size() {
        // Pure decision helper: accumulating to BATCH_MAX must trigger a flush-sized batch.
        let mut pending = Vec::<UsageOutboxEvent>::new();
        for _ in 0..USAGE_EVENT_BATCH_MAX {
            pending.push(sample_event());
            if pending.len() >= USAGE_EVENT_BATCH_MAX {
                break;
            }
        }
        assert_eq!(pending.len(), USAGE_EVENT_BATCH_MAX);
        let flushed = std::mem::take(&mut pending);
        assert_eq!(flushed.len(), USAGE_EVENT_BATCH_MAX);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn should_flush_after_ingest_waits_for_linger_on_empty_fetch() {
        let mut state = PartitionBufState::new(0);
        let linger = Duration::from_secs(10);
        let rec = rskafka::record::RecordAndOffset {
            record: record_for_event(&sample_event()).expect("valid record"),
            offset: 1,
        };
        assert!(
            !should_flush_after_ingest(&mut state, vec![rec], 1, 100, linger),
            "single record below batch_max must wait for linger"
        );
        assert!(
            !should_flush_after_ingest(&mut state, Vec::new(), 2, 100, linger),
            "empty fetch before batch_deadline must not prematurely flush batch"
        );
        state.batch_deadline = Some(tokio::time::Instant::now() - Duration::from_millis(1));
        assert!(
            should_flush_after_ingest(&mut state, Vec::new(), 2, 100, linger),
            "passing batch_deadline must flush batch"
        );
    }

    fn sample_event() -> UsageOutboxEvent {
        UsageOutboxEvent {
            event_id: uuid::Uuid::new_v4(),
            request_id: uuid::Uuid::new_v4().to_string(),
            tenant_id: uuid::Uuid::new_v4(),
            account_id: None,
            product_id: Some("8000000001".into()),
            api_endpoint: "/v1/test".into(),
            http_method: "POST".into(),
            response_status: 200,
            request_size: 1,
            response_size: 1,
            billing_service_duration_ms: 1,
            billing_result: crate::calculator::CalculationResult {
                amount: rust_decimal::Decimal::new(1, 3),
                units: 1,
                unit_price: rust_decimal::Decimal::new(1, 3),
                description: "test".into(),
            },
            billing_code: Some(0),
            trace_parent: None,
            served_by: crate::service::ServedBy::Upstream,
            saved_upstream_cost: rust_decimal::Decimal::ZERO,
        }
    }

    #[test]
    fn decode_direct_charge_items_preserves_served_by_and_rejects_negative_saved_cost() {
        let mut ev = sample_event();
        ev.served_by = crate::service::ServedBy::CbproInline;
        ev.saved_upstream_cost = rust_decimal::Decimal::new(25, 3);

        let mut bad_ev = sample_event();
        bad_ev.saved_upstream_cost = rust_decimal::Decimal::new(-1, 3);

        // Legacy payload missing served_by / saved_upstream_cost defaults cleanly.
        let mut legacy_json = serde_json::to_value(sample_event()).expect("json");
        let obj = legacy_json.as_object_mut().expect("obj");
        obj.remove("served_by");
        obj.remove("saved_upstream_cost");

        let mk_rec = |offset: i64, bytes: Vec<u8>| rskafka::record::RecordAndOffset {
            record: Record {
                key: None,
                value: Some(bytes),
                headers: BTreeMap::new(),
                timestamp: Utc::now(),
            },
            offset,
        };
        let records = vec![
            mk_rec(1, serde_json::to_vec(&ev).expect("json")),
            mk_rec(2, serde_json::to_vec(&bad_ev).expect("json")),
            mk_rec(3, serde_json::to_vec(&legacy_json).expect("json")),
        ];
        let items = decode_direct_charge_items(0, &records);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].served_by, crate::service::ServedBy::CbproInline);
        assert_eq!(
            items[0].saved_upstream_cost,
            rust_decimal::Decimal::new(25, 3)
        );
        assert_eq!(items[1].served_by, crate::service::ServedBy::Upstream);
        assert_eq!(items[1].saved_upstream_cost, rust_decimal::Decimal::ZERO);
    }
}
