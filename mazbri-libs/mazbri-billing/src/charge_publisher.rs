//! Asynchronous WAL-flush-gated publisher for settled billing charge receipts
//! (`mazbri-billing-charges` -> `ClickHouse` `billing_charges`).
//!
//! * Direct-charge path (`UsageEventConsumer` / `UsageOutboxWorker`): after `tx.commit()` returns
//!   under `synchronous_commit = off`, samples `pg_current_wal_insert_lsn()` once on the primary
//!   write pool and non-blockingly enqueues `(Some(commit_lsn), receipts)`.
//! * Background worker: polls `pg_current_wal_flush_lsn()` every `flush_poll_ms` (default 100ms),
//!   releases all batches with `commit_lsn <= flushed_lsn`, and produces `JSONEachRow` payloads
//!   partitioned by `tenant_id` with automatic broker reconnect + exponential backoff.
//! * L3 heal path (`ReconcileJob`): uses `publish_heal` (`commit_lsn = None`) to bypass WAL wait
//!   and immediately re-emit receipts already confirmed durable in `billing_event_dedup`.

use crate::metrics::{BILLING_CHARGE_PUBLISH_FAILED_TOTAL, BILLING_CHARGE_PUBLISH_TOTAL};
use crate::usage_events::partition_for;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rskafka::client::partition::{Compression, PartitionClient, UnknownTopicHandling};
use rskafka::client::{ClientBuilder, Credentials, SaslConfig};
use rskafka::record::Record;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

const DEFAULT_QUEUE_CAPACITY: usize = 4096;
const DEFAULT_FLUSH_POLL_MS: u64 = 100;
const DEFAULT_PRODUCE_TIMEOUT_MS: u64 = 5000;
const MAX_PENDING_WAL_BATCHES: usize = 8192;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const MIN_RECONNECT_BACKOFF: Duration = Duration::from_millis(200);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

/// `[billing_charges_kafka]` in `mazbri-billing` config.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BillingChargesKafkaConfig {
    pub enabled: bool,
    pub brokers: Vec<String>,
    pub topic: String,
    /// `SCRAM-SHA-256` | `SCRAM-SHA-512` | `PLAIN` | empty (no SASL).
    pub sasl_mechanism: String,
    pub username: String,
    pub password: String,
    pub queue_capacity: usize,
    pub flush_poll_ms: u64,
    pub produce_timeout_ms: u64,
}

impl std::fmt::Debug for BillingChargesKafkaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingChargesKafkaConfig")
            .field("enabled", &self.enabled)
            .field("brokers", &self.brokers)
            .field("topic", &self.topic)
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
            .field("queue_capacity", &self.queue_capacity)
            .field("flush_poll_ms", &self.flush_poll_ms)
            .field("produce_timeout_ms", &self.produce_timeout_ms)
            .finish()
    }
}

impl Default for BillingChargesKafkaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            brokers: Vec::new(),
            topic: "mazbri-billing-charges".into(),
            sasl_mechanism: "SCRAM-SHA-256".into(),
            username: String::new(),
            password: String::new(),
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            flush_poll_ms: DEFAULT_FLUSH_POLL_MS,
            produce_timeout_ms: DEFAULT_PRODUCE_TIMEOUT_MS,
        }
    }
}

impl BillingChargesKafkaConfig {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && !self.brokers.is_empty()
    }

    /// Validate configuration bounds when enabled.
    ///
    /// # Errors
    ///
    /// Returns an error description when any required parameter is missing or out of bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if self.brokers.is_empty() {
            return Err("billing_charges_kafka.brokers must not be empty when enabled".into());
        }
        if self.topic.trim().is_empty() {
            return Err("billing_charges_kafka.topic must not be empty".into());
        }
        if self.queue_capacity < 64 {
            return Err("billing_charges_kafka.queue_capacity must be >= 64".into());
        }
        if self.flush_poll_ms < 10 {
            return Err("billing_charges_kafka.flush_poll_ms must be >= 10".into());
        }
        if self.produce_timeout_ms < 500 {
            return Err("billing_charges_kafka.produce_timeout_ms must be >= 500".into());
        }
        Ok(())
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeReceiptSource {
    Direct,
    Heal,
}

impl ChargeReceiptSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Heal => "heal",
        }
    }
}

/// Settled billing receipt written to Redpanda `mazbri-billing-charges` -> `ClickHouse` `billing_charges`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChargeReceipt {
    pub recorded_at: DateTime<Utc>,
    pub charged_at: DateTime<Utc>,
    pub version: u64,
    pub event_id: Uuid,
    pub request_id: String,
    pub tenant_id: Uuid,
    pub product_id: String,
    pub billable_units: i64,
    pub billable_amount: Decimal,
    pub source: ChargeReceiptSource,
}

const TIMESTAMP_MS_MASK: u64 = (1u64 << 48) - 1;

fn timestamp_ms_u64(dt: DateTime<Utc>) -> u64 {
    let ms = u64::try_from(dt.timestamp_millis().max(0)).unwrap_or(0);
    ms & TIMESTAMP_MS_MASK
}

/// Format UTC timestamp as Unix epoch seconds with 3 fractional digits (`"1765891200.123"`),
/// avoiding `ClickHouse` server timezone (`Asia/Shanghai`) drift in `JSONEachRow`.
#[must_use]
pub fn format_ch_epoch_ms(dt: DateTime<Utc>) -> String {
    let ms = dt.timestamp_millis();
    let secs = ms.div_euclid(1000);
    let frac = ms.rem_euclid(1000);
    format!("{secs}.{frac:03}")
}

/// Format `Decimal` as fixed 6-decimal-place string (`"0.015000"`).
#[must_use]
pub fn format_ch_decimal6(amount: Decimal) -> String {
    format!("{amount:.6}")
}

/// Parameters for constructing an authoritative direct-charge receipt (`source = "direct"`).
pub struct DirectChargeReceiptInput<'a> {
    pub recorded_at: DateTime<Utc>,
    pub charged_at: DateTime<Utc>,
    pub event_id: Uuid,
    pub request_id: String,
    pub tenant_id: Uuid,
    pub product_id: Option<&'a str>,
    pub billable_units: i64,
    pub billable_amount: Decimal,
}

impl ChargeReceipt {
    /// Construct an authoritative direct-charge receipt (`source = "direct"`, priority tier 2).
    #[must_use]
    pub fn direct(input: DirectChargeReceiptInput<'_>) -> Self {
        let version = (2u64 << 48) | timestamp_ms_u64(input.charged_at);
        Self {
            recorded_at: input.recorded_at,
            charged_at: input.charged_at,
            version,
            event_id: input.event_id,
            request_id: input.request_id,
            tenant_id: input.tenant_id,
            product_id: input.product_id.unwrap_or("").to_string(),
            billable_units: input.billable_units,
            billable_amount: input.billable_amount,
            source: ChargeReceiptSource::Direct,
        }
    }

    /// Construct an L3 self-heal receipt (`source = "heal"`, priority tier 1, `charged_at = recorded_at`).
    #[must_use]
    pub fn heal(
        recorded_at: DateTime<Utc>,
        event_id: Uuid,
        request_id: String,
        tenant_id: Uuid,
        product_id: Option<&str>,
        billable_units: i64,
        billable_amount: Decimal,
    ) -> Self {
        let version = (1u64 << 48) | timestamp_ms_u64(recorded_at);
        Self {
            recorded_at,
            charged_at: recorded_at,
            version,
            event_id,
            request_id,
            tenant_id,
            product_id: product_id.unwrap_or("").to_string(),
            billable_units,
            billable_amount,
            source: ChargeReceiptSource::Heal,
        }
    }

    /// Serialize to a single `ClickHouse` `JSONEachRow` UTF-8 JSON line.
    ///
    /// # Errors
    ///
    /// Returns a JSON serialization error (infallible for well-formed UTF-8 fields).
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        #[derive(Serialize)]
        struct WireReceipt<'a> {
            recorded_at: String,
            charged_at: String,
            version: u64,
            event_id: String,
            request_id: &'a str,
            tenant_id: String,
            product_id: &'a str,
            billable_units: i64,
            billable_amount: String,
            source: &'static str,
        }

        let wire = WireReceipt {
            recorded_at: format_ch_epoch_ms(self.recorded_at),
            charged_at: format_ch_epoch_ms(self.charged_at),
            version: self.version,
            event_id: self.event_id.to_string(),
            request_id: &self.request_id,
            tenant_id: self.tenant_id.to_string(),
            product_id: &self.product_id,
            billable_units: self.billable_units,
            billable_amount: format_ch_decimal6(self.billable_amount),
            source: self.source.as_str(),
        };
        serde_json::to_vec(&wire)
    }
}

/// Parse `PostgreSQL` `pg_lsn` text (`XXXXXXXX/YYYYYYYY`) into monotonic `u64`.
///
/// # Errors
///
/// Returns an error if the LSN string is malformed.
pub fn parse_pg_lsn(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    let (hi_hex, lo_hex) = trimmed
        .split_once('/')
        .ok_or_else(|| format!("invalid pg_lsn '{trimmed}': missing '/'"))?;
    let hi = u32::from_str_radix(hi_hex, 16)
        .map_err(|e| format!("invalid pg_lsn high segment '{hi_hex}': {e}"))?;
    let lo = u32::from_str_radix(lo_hex, 16)
        .map_err(|e| format!("invalid pg_lsn low segment '{lo_hex}': {e}"))?;
    Ok((u64::from(hi) << 32) | u64::from(lo))
}

/// Sample cluster WAL insert LSN on the primary write pool right after `tx.commit()`.
///
/// # Errors
///
/// Returns an error on query failure or malformed LSN output.
pub async fn current_wal_insert_lsn(db: &PgPool) -> Result<u64, String> {
    let raw: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
        .fetch_one(db)
        .await
        .map_err(|e| format!("pg_current_wal_insert_lsn failed: {e}"))?;
    parse_pg_lsn(&raw)
}

/// Sample cluster WAL flush LSN on the primary write pool.
///
/// # Errors
///
/// Returns an error on query failure or malformed LSN output.
pub async fn current_wal_flush_lsn(db: &PgPool) -> Result<u64, String> {
    let raw: String = sqlx::query_scalar("SELECT pg_current_wal_flush_lsn()::text")
        .fetch_one(db)
        .await
        .map_err(|e| format!("pg_current_wal_flush_lsn failed: {e}"))?;
    parse_pg_lsn(&raw)
}

#[async_trait]
trait WalFlushProbe: Send + Sync {
    async fn flush_lsn(&self) -> Result<u64, String>;
}

struct PgWalFlushProbe {
    db: PgPool,
}

#[async_trait]
impl WalFlushProbe for PgWalFlushProbe {
    async fn flush_lsn(&self) -> Result<u64, String> {
        current_wal_flush_lsn(&self.db).await
    }
}

#[async_trait]
trait ChargeSink: Send + Sync {
    async fn send_receipts(&self, receipts: &[ChargeReceipt]) -> Result<(), String>;
}

struct RedpandaChargeSink {
    cfg: BillingChargesKafkaConfig,
    clients: tokio::sync::Mutex<Option<Vec<Arc<PartitionClient>>>>,
    backoff: tokio::sync::Mutex<(Duration, Option<Instant>)>,
}

impl RedpandaChargeSink {
    fn new(cfg: BillingChargesKafkaConfig) -> Self {
        Self {
            cfg,
            clients: tokio::sync::Mutex::new(None),
            backoff: tokio::sync::Mutex::new((MIN_RECONNECT_BACKOFF, None)),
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
                return Err("broker reconnect backoff active".into());
            }
        }

        let connect_res = self.connect_partitions().await;
        match connect_res {
            Ok(pcs) => {
                *self.clients.lock().await = Some(pcs.clone());
                *self.backoff.lock().await = (MIN_RECONNECT_BACKOFF, None);
                info!(
                    topic = %self.cfg.topic,
                    partitions = pcs.len(),
                    "BillingChargePublisher connected to Redpanda"
                );
                Ok(pcs)
            }
            Err(err) => {
                let mut b = self.backoff.lock().await;
                let delay = b.0;
                b.1 = Some(Instant::now() + delay);
                b.0 = (delay * 2).min(MAX_RECONNECT_BACKOFF);
                BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                    .with_label_values(&["connect"])
                    .inc();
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
            .client_id("mazbri-billing-charges-publisher");
        if let Some(sasl) = self.cfg.sasl() {
            builder = builder.sasl_config(sasl);
        }
        let timeout = Duration::from_millis(self.cfg.produce_timeout_ms);
        let client = tokio::time::timeout(timeout, builder.build())
            .await
            .map_err(|_| "connect broker timeout".to_string())?
            .map_err(|e| format!("connect broker failed: {e}"))?;

        let topics = tokio::time::timeout(timeout, client.list_topics())
            .await
            .map_err(|_| "list_topics timeout".to_string())?
            .map_err(|e| format!("list_topics failed: {e}"))?;

        let partition_count = topics
            .into_iter()
            .find(|t| t.name == self.cfg.topic)
            .map(|t| t.partitions.len())
            .ok_or_else(|| format!("topic '{}' not found on broker", self.cfg.topic))?;

        let partition_count_i32 = i32::try_from(partition_count)
            .map_err(|_| format!("invalid partition count {partition_count}"))?;
        if partition_count_i32 < 1 {
            return Err(format!("topic '{}' has 0 partitions", self.cfg.topic));
        }

        let mut pcs = Vec::with_capacity(partition_count);
        for p in 0..partition_count_i32 {
            let pc = tokio::time::timeout(
                timeout,
                client.partition_client(self.cfg.topic.clone(), p, UnknownTopicHandling::Error),
            )
            .await
            .map_err(|_| format!("partition {p} client timeout"))?
            .map_err(|e| format!("partition {p} client failed: {e}"))?;
            pcs.push(Arc::new(pc));
        }
        Ok(pcs)
    }
}

#[async_trait]
impl ChargeSink for RedpandaChargeSink {
    async fn send_receipts(&self, receipts: &[ChargeReceipt]) -> Result<(), String> {
        if receipts.is_empty() {
            return Ok(());
        }
        let pcs = self.ensure_clients().await?;
        let part_count = i32::try_from(pcs.len()).unwrap_or(1).max(1);
        let mut by_partition: BTreeMap<usize, Vec<Record>> = BTreeMap::new();
        for receipt in receipts {
            let value = receipt
                .to_json_bytes()
                .map_err(|e| format!("serialize charge receipt: {e}"))?;
            let part = usize::try_from(partition_for(receipt.tenant_id.as_bytes(), part_count))
                .unwrap_or(0);
            by_partition.entry(part).or_default().push(Record {
                key: Some(receipt.tenant_id.as_bytes().to_vec()),
                value: Some(value),
                headers: BTreeMap::new(),
                timestamp: receipt.charged_at,
            });
        }

        let timeout = Duration::from_millis(self.cfg.produce_timeout_ms);
        for (part, records) in by_partition {
            let Some(pc) = pcs.get(part) else {
                continue;
            };
            let res =
                tokio::time::timeout(timeout, pc.produce(records, Compression::NoCompression))
                    .await
                    .map_err(|_| format!("produce timeout on partition {part}"))
                    .and_then(|r| {
                        r.map_err(|e| format!("produce failed on partition {part}: {e}"))
                    });
            if let Err(err) = res {
                self.invalidate_clients().await;
                return Err(err);
            }
        }
        Ok(())
    }
}

enum PublishCmd {
    WalGated {
        commit_lsn: u64,
        receipts: Vec<ChargeReceipt>,
    },
    ImmediateHeal {
        receipts: Vec<ChargeReceipt>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
}

/// Cloneable handle for non-blocking post-commit receipt publishing and L3 direct heal publishing.
#[derive(Clone)]
pub struct BillingChargePublisher {
    tx: mpsc::Sender<PublishCmd>,
}

/// Trait allowing `ReconcileJob` to directly emit healed receipts without WAL waiting (and mock in tests).
#[async_trait]
pub trait ChargeHealPublisher: Send + Sync {
    async fn publish_heal(&self, receipts: Vec<ChargeReceipt>) -> Result<usize, String>;
}

#[async_trait]
impl ChargeHealPublisher for BillingChargePublisher {
    async fn publish_heal(&self, receipts: Vec<ChargeReceipt>) -> Result<usize, String> {
        if receipts.is_empty() {
            return Ok(0);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PublishCmd::ImmediateHeal {
                receipts,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                    .with_label_values(&["closed"])
                    .inc();
                "BillingChargePublisher channel closed".to_string()
            })?;
        reply_rx
            .await
            .map_err(|_| "BillingChargePublisher worker dropped heal reply".to_string())?
    }
}

impl BillingChargePublisher {
    /// Create a publisher handle and spawn its background WAL-gated worker.
    ///
    /// # Errors
    ///
    /// Returns an error if `cfg` fails validation.
    pub fn spawn(
        cfg: BillingChargesKafkaConfig,
        db: PgPool,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(Self, tokio::task::JoinHandle<()>), String> {
        cfg.validate()?;
        let queue_capacity = cfg.queue_capacity;
        let poll_interval = Duration::from_millis(cfg.flush_poll_ms);
        let probe: Arc<dyn WalFlushProbe> = Arc::new(PgWalFlushProbe { db });
        let sink: Arc<dyn ChargeSink> = Arc::new(RedpandaChargeSink::new(cfg));
        Ok(Self::spawn_with_deps(
            queue_capacity,
            poll_interval,
            probe,
            sink,
            shutdown,
        ))
    }

    fn spawn_with_deps(
        queue_capacity: usize,
        poll_interval: Duration,
        probe: Arc<dyn WalFlushProbe>,
        sink: Arc<dyn ChargeSink>,
        shutdown: watch::Receiver<bool>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(queue_capacity.max(1));
        let handle = tokio::spawn(run_publisher_worker(
            rx,
            poll_interval,
            probe,
            sink,
            shutdown,
        ));
        (Self { tx }, handle)
    }

    /// Non-blockingly enqueue receipts committed at `commit_lsn`.
    /// Never blocks or returns an error to the caller; failures are logged and counted.
    pub fn enqueue_after_commit(&self, commit_lsn: u64, receipts: Vec<ChargeReceipt>) {
        if receipts.is_empty() {
            return;
        }
        let count = receipts.len();
        match self.tx.try_send(PublishCmd::WalGated {
            commit_lsn,
            receipts,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                    .with_label_values(&["queue_full"])
                    .inc_by(mazbri_core::num::usize_to_f64(count));
                warn!(
                    dropped = count,
                    commit_lsn,
                    "BillingChargePublisher queue full; dropping batch (L3 reconcile will self-heal)"
                );
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                    .with_label_values(&["closed"])
                    .inc_by(mazbri_core::num::usize_to_f64(count));
                warn!(
                    dropped = count,
                    commit_lsn, "BillingChargePublisher channel closed; dropping batch"
                );
            }
        }
    }

    /// Sample `pg_current_wal_insert_lsn()` once after commit and enqueue receipts non-blockingly.
    pub async fn sample_lsn_and_enqueue(&self, db: &PgPool, receipts: Vec<ChargeReceipt>) {
        if receipts.is_empty() {
            return;
        }
        match current_wal_insert_lsn(db).await {
            Ok(lsn) => self.enqueue_after_commit(lsn, receipts),
            Err(err) => {
                let count = receipts.len();
                BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                    .with_label_values(&["lsn_query"])
                    .inc_by(mazbri_core::num::usize_to_f64(count));
                warn!(
                    dropped = count,
                    error = %err,
                    "Failed to sample pg_current_wal_insert_lsn after commit; L3 reconcile will self-heal"
                );
            }
        }
    }
}

struct PublisherWorkerState {
    pending_wal: Vec<(u64, Vec<ChargeReceipt>)>,
    last_flushed_lsn: u64,
}

impl PublisherWorkerState {
    fn new() -> Self {
        Self {
            pending_wal: Vec::new(),
            last_flushed_lsn: 0,
        }
    }

    fn push_wal_gated(&mut self, commit_lsn: u64, receipts: Vec<ChargeReceipt>) {
        if self.pending_wal.len() >= MAX_PENDING_WAL_BATCHES {
            let dropped = self.pending_wal.remove(0);
            let count = dropped.1.len();
            BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                .with_label_values(&["wal_timeout"])
                .inc_by(mazbri_core::num::usize_to_f64(count));
            warn!(
                dropped = count,
                dropped_lsn = dropped.0,
                "BillingChargePublisher pending WAL buffer cap reached; dropping oldest batch"
            );
        }
        self.pending_wal.push((commit_lsn, receipts));
    }

    fn take_ready(&mut self, flushed_lsn: u64) -> Vec<ChargeReceipt> {
        self.last_flushed_lsn = self.last_flushed_lsn.max(flushed_lsn);
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for (lsn, batch) in self.pending_wal.drain(..) {
            if lsn <= self.last_flushed_lsn {
                ready.extend(batch);
            } else {
                remaining.push((lsn, batch));
            }
        }
        self.pending_wal = remaining;
        ready
    }
}

async fn emit_batch(
    sink: &dyn ChargeSink,
    receipts: &[ChargeReceipt],
    source: ChargeReceiptSource,
) -> Result<usize, String> {
    if receipts.is_empty() {
        return Ok(0);
    }
    let count = receipts.len();
    match sink.send_receipts(receipts).await {
        Ok(()) => {
            BILLING_CHARGE_PUBLISH_TOTAL
                .with_label_values(&[source.as_str()])
                .inc_by(mazbri_core::num::usize_to_f64(count));
            debug!(
                count,
                source = source.as_str(),
                "Published billing charge receipts"
            );
            Ok(count)
        }
        Err(err) => {
            BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                .with_label_values(&["produce"])
                .inc_by(mazbri_core::num::usize_to_f64(count));
            warn!(
                count,
                source = source.as_str(),
                error = %err,
                "Failed to publish billing charge receipts (L3 reconcile will self-heal)"
            );
            Err(err)
        }
    }
}

async fn drain_commands(
    rx: &mut mpsc::Receiver<PublishCmd>,
    state: &mut PublisherWorkerState,
    sink: &dyn ChargeSink,
) {
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            PublishCmd::WalGated {
                commit_lsn,
                receipts,
            } => state.push_wal_gated(commit_lsn, receipts),
            PublishCmd::ImmediateHeal { receipts, reply } => {
                let res = emit_batch(sink, &receipts, ChargeReceiptSource::Heal).await;
                let _ = reply.send(res);
            }
        }
    }
}

async fn flush_wal_gated(
    state: &mut PublisherWorkerState,
    probe: &dyn WalFlushProbe,
    sink: &dyn ChargeSink,
) {
    if state.pending_wal.is_empty() {
        return;
    }
    match probe.flush_lsn().await {
        Ok(flushed_lsn) => {
            let ready = state.take_ready(flushed_lsn);
            if !ready.is_empty() {
                let _ = emit_batch(sink, &ready, ChargeReceiptSource::Direct).await;
            }
        }
        Err(err) => {
            BILLING_CHARGE_PUBLISH_FAILED_TOTAL
                .with_label_values(&["lsn_query"])
                .inc();
            warn!(
                pending_batches = state.pending_wal.len(),
                error = %err,
                "pg_current_wal_flush_lsn poll failed; deferring charge receipt publish"
            );
        }
    }
}

async fn run_publisher_worker(
    mut rx: mpsc::Receiver<PublishCmd>,
    poll_interval: Duration,
    probe: Arc<dyn WalFlushProbe>,
    sink: Arc<dyn ChargeSink>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut state = PublisherWorkerState::new();
    let mut ticker = tokio::time::interval(poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            maybe_cmd = rx.recv() => {
                match maybe_cmd {
                    Some(PublishCmd::WalGated { commit_lsn, receipts }) => {
                        state.push_wal_gated(commit_lsn, receipts);
                        drain_commands(&mut rx, &mut state, sink.as_ref()).await;
                    }
                    Some(PublishCmd::ImmediateHeal { receipts, reply }) => {
                        let res = emit_batch(sink.as_ref(), &receipts, ChargeReceiptSource::Heal).await;
                        let _ = reply.send(res);
                        drain_commands(&mut rx, &mut state, sink.as_ref()).await;
                    }
                    None => break,
                }
            }
            _ = ticker.tick() => {
                drain_commands(&mut rx, &mut state, sink.as_ref()).await;
                flush_wal_gated(&mut state, probe.as_ref(), sink.as_ref()).await;
            }
        }
    }

    // Graceful shutdown: drain for up to 1s waiting for WAL flush.
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    loop {
        drain_commands(&mut rx, &mut state, sink.as_ref()).await;
        flush_wal_gated(&mut state, probe.as_ref(), sink.as_ref()).await;
        if state.pending_wal.is_empty() || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !state.pending_wal.is_empty() {
        let remaining: usize = state.pending_wal.iter().map(|(_, b)| b.len()).sum();
        warn!(
            remaining,
            "BillingChargePublisher shutdown finished with unflushed WAL batches; L3 reconcile will self-heal"
        );
    }
    info!("BillingChargePublisher stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct MockProbe {
        flushed: Arc<AtomicU64>,
    }

    #[async_trait]
    impl WalFlushProbe for MockProbe {
        async fn flush_lsn(&self) -> Result<u64, String> {
            Ok(self.flushed.load(Ordering::Acquire))
        }
    }

    struct MockSink {
        fail_next: Arc<AtomicBool>,
        published: Arc<Mutex<Vec<ChargeReceipt>>>,
    }

    #[async_trait]
    impl ChargeSink for MockSink {
        async fn send_receipts(&self, receipts: &[ChargeReceipt]) -> Result<(), String> {
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err("injected broker disconnect".into());
            }
            self.published
                .lock()
                .expect("lock")
                .extend_from_slice(receipts);
            Ok(())
        }
    }

    #[test]
    fn parse_pg_lsn_and_wire_format_are_exact() {
        assert_eq!(parse_pg_lsn("0/16B3748").expect("lsn"), 0x016B_3748);
        assert_eq!(
            parse_pg_lsn("1A/FFFFFFFF").expect("lsn"),
            (0x1Au64 << 32) | 0xFFFF_FFFF
        );
        assert!(parse_pg_lsn("bad").is_err());

        let recorded_at = DateTime::from_timestamp_millis(1_765_891_200_123).expect("ts");
        let charged_at = DateTime::from_timestamp_millis(1_765_891_200_456).expect("ts");
        let event_id = Uuid::now_v7();
        let tenant_id = Uuid::now_v7();

        let direct = ChargeReceipt::direct(DirectChargeReceiptInput {
            recorded_at,
            charged_at,
            event_id,
            request_id: "req-1".into(),
            tenant_id,
            product_id: None,
            billable_units: 1,
            billable_amount: Decimal::from_str("0.015").expect("dec"),
        });
        let heal = ChargeReceipt::heal(
            recorded_at + chrono::Duration::seconds(5),
            event_id,
            "req-1".into(),
            tenant_id,
            Some("8000000001"),
            1,
            Decimal::from_str("0.015").expect("dec"),
        );
        assert!(
            direct.version > heal.version,
            "direct receipt version must always beat heal even with +5s clock skew"
        );
        assert_eq!(direct.version >> 48, 2);
        assert_eq!(heal.version >> 48, 1);

        let val: serde_json::Value =
            serde_json::from_slice(&direct.to_json_bytes().expect("json")).expect("parse");
        assert_eq!(val["recorded_at"], "1765891200.123");
        assert_eq!(val["charged_at"], "1765891200.456");
        assert_eq!(val["version"], direct.version);
        assert_eq!(val["event_id"], event_id.to_string());
        assert_eq!(val["tenant_id"], tenant_id.to_string());
        assert_eq!(val["product_id"], "");
        assert_eq!(val["billable_units"], 1);
        assert_eq!(val["billable_amount"], "0.015000");
        assert_eq!(val["source"], "direct");
    }

    #[tokio::test]
    async fn wal_flush_gate_holds_batches_until_flushed_and_heal_bypasses_gate() {
        let flushed = Arc::new(AtomicU64::new(100));
        let fail_next = Arc::new(AtomicBool::new(false));
        let sent_log = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let (publisher, handle) = BillingChargePublisher::spawn_with_deps(
            16,
            Duration::from_millis(20),
            Arc::new(MockProbe {
                flushed: Arc::clone(&flushed),
            }),
            Arc::new(MockSink {
                fail_next: Arc::clone(&fail_next),
                published: Arc::clone(&sent_log),
            }),
            shutdown_rx,
        );

        let now = Utc::now();
        let r_direct = ChargeReceipt::direct(DirectChargeReceiptInput {
            recorded_at: now,
            charged_at: now,
            event_id: Uuid::now_v7(),
            request_id: "req-direct".into(),
            tenant_id: Uuid::now_v7(),
            product_id: Some("P1"),
            billable_units: 1,
            billable_amount: Decimal::ZERO,
        });
        let r_heal = ChargeReceipt::heal(
            now,
            Uuid::now_v7(),
            "req-heal".into(),
            Uuid::now_v7(),
            Some("P1"),
            1,
            Decimal::new(10, 3),
        );

        // Enqueue at commit_lsn 200 while flushed is 100 -> must NOT be published yet.
        publisher.enqueue_after_commit(200, vec![r_direct.clone()]);
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(sent_log.lock().expect("lock").is_empty());

        // Heal bypasses WAL gate immediately.
        let healed = publisher
            .publish_heal(vec![r_heal.clone()])
            .await
            .expect("heal ok");
        assert_eq!(healed, 1);
        assert_eq!(sent_log.lock().expect("lock").len(), 1);
        assert_eq!(sent_log.lock().expect("lock")[0].event_id, r_heal.event_id);

        // Advance flush LSN to 200 -> direct receipt (including 0-amount) is released.
        flushed.store(200, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(70)).await;
        {
            let got = sent_log.lock().expect("lock");
            assert_eq!(got.len(), 2);
            assert_eq!(got[1].event_id, r_direct.event_id);
        }

        // Inject transient send failure -> subsequent batch still succeeds (no worker crash).
        fail_next.store(true, Ordering::Release);
        let r_fail = ChargeReceipt::direct(DirectChargeReceiptInput {
            recorded_at: now,
            charged_at: now,
            event_id: Uuid::now_v7(),
            request_id: "req-fail".into(),
            tenant_id: Uuid::now_v7(),
            product_id: Some("P2"),
            billable_units: 1,
            billable_amount: Decimal::new(5, 3),
        });
        publisher.enqueue_after_commit(200, vec![r_fail]);
        tokio::time::sleep(Duration::from_millis(70)).await;

        let r_recover = ChargeReceipt::direct(DirectChargeReceiptInput {
            recorded_at: now,
            charged_at: now,
            event_id: Uuid::now_v7(),
            request_id: "req-recover".into(),
            tenant_id: Uuid::now_v7(),
            product_id: Some("P2"),
            billable_units: 1,
            billable_amount: Decimal::new(5, 3),
        });
        publisher.enqueue_after_commit(200, vec![r_recover.clone()]);
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(
            sent_log
                .lock()
                .expect("lock")
                .iter()
                .any(|r| r.event_id == r_recover.event_id)
        );

        let _ = shutdown_tx.send(true);
        handle.await.expect("worker exit");
    }

    #[test]
    fn enqueue_after_commit_is_non_blocking_when_channel_full() {
        let (tx, _rx) = mpsc::channel(1);
        let publisher = BillingChargePublisher { tx };
        let now = Utc::now();
        let make = || {
            ChargeReceipt::direct(DirectChargeReceiptInput {
                recorded_at: now,
                charged_at: now,
                event_id: Uuid::now_v7(),
                request_id: "req".into(),
                tenant_id: Uuid::now_v7(),
                product_id: None,
                billable_units: 1,
                billable_amount: Decimal::new(1, 3),
            })
        };
        publisher.enqueue_after_commit(10, vec![make()]);
        // Second call fills/drops without blocking or panicking.
        publisher.enqueue_after_commit(11, vec![make()]);
    }
}
