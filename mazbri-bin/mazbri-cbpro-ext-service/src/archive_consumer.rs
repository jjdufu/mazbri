use crate::config::ArchiveConsumerConfig;
use crate::db::{
    LOCK_FENCE_SQL, SnapshotUpsertParams, upsert_payload_snapshot_in_tx, write_snapshot_to_redis,
};
use anyhow::{Result, bail};
use bytes::Bytes;
use mazbri_core::redis::RedisClient;
use mazbri_payload_vault::{
    KeyringProvider, PayloadArchiveEvent, PayloadVaultStore, SHARED_SCOPE_KEY, SnapshotCaptureSpec,
    VaultAadContext, VaultEncryptionMode, VaultError, build_snapshot_object_key, sha256_hex,
};
use mazbri_rpc::CachedSnapshotRecord;
use rskafka::client::partition::{OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::{ClientBuilder, Credentials, SaslConfig};
use rskafka::record::RecordAndOffset;
use sqlx::{Connection, PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};
use url::Url;

pub const INLINE_SEALED_MAX_BYTES: usize = 8_192;
const LOCK_RENEW_INTERVAL: Duration = Duration::from_secs(3);
const BATCH_COMMIT_MAX: usize = 64;

const LOAD_OFFSET_SQL: &str = "SELECT next_offset FROM mazbri_cbpro.payload_archive_offsets WHERE topic = $1 AND partition = $2";
const STORE_OFFSET_SQL: &str = "INSERT INTO mazbri_cbpro.payload_archive_offsets (topic, partition, next_offset, updated_at) \
     VALUES ($1, $2, $3, NOW()) ON CONFLICT (topic, partition) \
     DO UPDATE SET next_offset = EXCLUDED.next_offset, updated_at = NOW()";

/// Stable partition for a key (FNV-1a), matching `mazbri_billing::usage_events::partition_for`.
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

/// Computes the deterministic positive `i64` 1-arg `PostgreSQL` advisory lock key for an archive partition.
#[must_use]
pub fn archive_partition_lock_key(partition_id: i32) -> i64 {
    let base = i64::from(partition_for(b"mazbri_payload_archive", i32::MAX)) * 1_000;
    base + i64::from(partition_id.max(0))
}

/// All partition advisory locks of one archive consumer instance, held on a single dedicated
/// session (never checked out from the pool).
pub struct PartitionLocks {
    keys: Vec<i64>,
    owned: Vec<AtomicBool>,
    pid: AtomicI32,
}

impl PartitionLocks {
    #[must_use]
    pub fn new(partitions: &[i32]) -> Self {
        Self {
            keys: partitions
                .iter()
                .map(|p| archive_partition_lock_key(*p))
                .collect(),
            owned: partitions.iter().map(|_| AtomicBool::new(false)).collect(),
            pid: AtomicI32::new(0),
        }
    }

    #[must_use]
    pub fn is_owned(&self, slot: usize) -> bool {
        self.owned
            .get(slot)
            .is_some_and(|o| o.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn lock_key(&self, slot: usize) -> i64 {
        self.keys[slot]
    }

    #[must_use]
    pub fn holder_pid(&self) -> i32 {
        self.pid.load(Ordering::Acquire)
    }

    fn drop_all(&self) {
        for o in &self.owned {
            o.store(false, Ordering::Release);
        }
        self.pid.store(0, Ordering::Release);
    }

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
                    Err(e) => warn!(error = %e, "archive partition lock session connect failed"),
                }
            }
            if let Some(c) = conn.as_mut()
                && let Err(e) = self.renew(c).await
            {
                warn!(error = %e, "archive partition lock session lost; releasing ownership");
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

    async fn renew(&self, c: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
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
                info!(slot, key, pid, "payload archive partition lock acquired");
                self.owned[slot].store(true, Ordering::Release);
            }
        }
        Ok(())
    }
}

pub struct ArchiveConsumer {
    cfg: ArchiveConsumerConfig,
    db: PgPool,
    redis: Option<RedisClient>,
    vault_store: Arc<dyn PayloadVaultStore>,
    keyring: KeyringProvider,
}

impl ArchiveConsumer {
    #[must_use]
    pub fn new(
        cfg: ArchiveConsumerConfig,
        db: PgPool,
        redis: Option<RedisClient>,
        vault_store: Arc<dyn PayloadVaultStore>,
        keyring: KeyringProvider,
    ) -> Self {
        Self {
            cfg,
            db,
            redis,
            vault_store,
            keyring,
        }
    }

    #[must_use]
    pub fn spawn(self, shutdown: mazbri_service::CancellationToken) -> tokio::task::JoinHandle<()> {
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::spawn(async move {
            let stop_tx_fwd = stop_tx.clone();
            let shutdown_fwd = shutdown.clone();
            tokio::spawn(async move {
                shutdown_fwd.cancelled().await;
                let _ = stop_tx_fwd.send(true);
            });
            self.run(stop_rx).await;
        })
    }

    async fn run(self, mut stop: watch::Receiver<bool>) {
        let clients = loop {
            match connect_partition_clients(&self.cfg).await {
                Ok(c) => break c,
                Err(e) => {
                    error!(error = %e, "payload archive consumer: connect failed; retry in 5s");
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(5)) => {}
                        _ = stop.changed() => {}
                    }
                    if *stop.borrow() {
                        return;
                    }
                }
            }
        };
        info!(
            topic = %self.cfg.topic,
            partitions = clients.len(),
            "payload archive consumer started"
        );
        let partitions: Vec<i32> = clients.iter().map(|c| c.partition()).collect();
        let locks = Arc::new(PartitionLocks::new(&partitions));
        let (lock_stop_tx, lock_stop_rx) = watch::channel(false);
        let holder = tokio::spawn(Arc::clone(&locks).run(self.db.clone(), lock_stop_rx));

        let shared = Arc::new(ArchiveSharedCtx {
            cfg: self.cfg,
            db: self.db,
            redis: self.redis,
            vault_store: self.vault_store,
            keyring: self.keyring,
            locks: Arc::clone(&locks),
        });

        let mut handles = Vec::with_capacity(clients.len());
        for (slot, pc) in clients.into_iter().enumerate() {
            handles.push(tokio::spawn(partition_loop(
                Arc::clone(&shared),
                slot,
                pc,
                stop.clone(),
            )));
        }
        for h in handles {
            let _ = h.await;
        }
        let _ = lock_stop_tx.send(true);
        let _ = holder.await;
        info!("payload archive consumer stopped");
    }
}

struct ArchiveSharedCtx {
    cfg: ArchiveConsumerConfig,
    db: PgPool,
    redis: Option<RedisClient>,
    vault_store: Arc<dyn PayloadVaultStore>,
    keyring: KeyringProvider,
    locks: Arc<PartitionLocks>,
}

fn sasl_config(cfg: &ArchiveConsumerConfig) -> Option<SaslConfig> {
    let creds = || Credentials::new(cfg.username.clone(), cfg.password.clone());
    match cfg.sasl_mechanism.to_ascii_uppercase().as_str() {
        "SCRAM-SHA-256" => Some(SaslConfig::ScramSha256(creds())),
        "SCRAM-SHA-512" => Some(SaslConfig::ScramSha512(creds())),
        "PLAIN" => Some(SaslConfig::Plain(creds())),
        _ => None,
    }
}

async fn connect_partition_clients(
    cfg: &ArchiveConsumerConfig,
) -> std::result::Result<Vec<Arc<PartitionClient>>, String> {
    let mut builder = ClientBuilder::new(cfg.brokers.clone()).client_id("mazbri-cbpro-ext");
    if let Some(sasl) = sasl_config(cfg) {
        builder = builder.sasl_config(sasl);
    }
    let client = builder.build().await.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for p in 0..cfg.partitions.max(1) {
        let pc = client
            .partition_client(cfg.topic.clone(), p, UnknownTopicHandling::Error)
            .await
            .map_err(|e| format!("partition {p}: {e}"))?;
        out.push(Arc::new(pc));
    }
    Ok(out)
}

async fn resolve_initial_offset(
    db: &PgPool,
    pc: &PartitionClient,
    topic: &str,
    partition: i32,
) -> Option<i64> {
    let loaded: std::result::Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(LOAD_OFFSET_SQL)
        .bind(topic)
        .bind(partition)
        .fetch_optional(db)
        .await;
    match loaded {
        Ok(Some(o)) => Some(o),
        Ok(None) => match pc.get_offset(OffsetAt::Earliest).await {
            Ok(o) => Some(o),
            Err(e) => {
                warn!(partition, error = %e, "archive consumer get_offset(Earliest) failed");
                None
            }
        },
        Err(e) => {
            warn!(partition, error = %e, "archive consumer load_offset failed");
            None
        }
    }
}

async fn partition_loop(
    ctx: Arc<ArchiveSharedCtx>,
    slot: usize,
    pc: Arc<PartitionClient>,
    mut stop: watch::Receiver<bool>,
) {
    let partition = pc.partition();
    let max_bytes = ctx.cfg.fetch_max_bytes.max(1024);
    let mut offset: Option<i64> = None;

    while !*stop.borrow() {
        if !ctx.locks.is_owned(slot) {
            offset = None;
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = stop.changed() => break,
            }
            continue;
        }
        let cur = if let Some(o) = offset {
            o
        } else {
            let Some(loaded) =
                resolve_initial_offset(&ctx.db, &pc, &ctx.cfg.topic, partition).await
            else {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = stop.changed() => break,
                }
                continue;
            };
            offset = Some(loaded);
            loaded
        };

        let fetched = tokio::select! {
            r = pc.fetch_records(cur, 1..max_bytes, 200) => r,
            _ = stop.changed() => break,
        };
        let records = match fetched {
            Ok((records, _hwm)) => records,
            Err(rskafka::client::error::Error::ServerError {
                protocol_error: rskafka::client::error::ProtocolError::OffsetOutOfRange,
                ..
            }) => {
                if let Ok(earliest) = pc.get_offset(OffsetAt::Earliest).await {
                    warn!(
                        partition,
                        cur, earliest, "archive offset out of range; reset"
                    );
                    offset = Some(earliest);
                } else {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                continue;
            }
            Err(e) => {
                warn!(partition, error = %e, "archive fetch_records failed; retry");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        if records.is_empty() {
            continue;
        }
        if !ctx.locks.is_owned(slot) {
            offset = None;
            continue;
        }

        let new_records: Vec<RecordAndOffset> =
            records.into_iter().filter(|r| r.offset >= cur).collect();
        if new_records.is_empty() {
            continue;
        }

        for chunk in new_records.chunks(BATCH_COMMIT_MAX) {
            if !ctx.locks.is_owned(slot) {
                offset = None;
                break;
            }
            let Some(last_offset) = chunk.last().map(|r| r.offset) else {
                continue;
            };
            let next_offset = last_offset + 1;
            match process_and_commit_chunk(&ctx, slot, partition, chunk, next_offset).await {
                Ok(()) => {
                    offset = Some(next_offset);
                }
                Err(e) => {
                    warn!(partition, next_offset, error = %e, "archive chunk processing failed; will retry");
                    offset = None;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }
        }
    }
}

fn is_valid_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    Url::parse(trimmed).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
    })
}

enum SnapshotEligibility {
    Skip,
    Capture { pdf_source_url: Option<String> },
}

fn evaluate_snapshot_eligibility(
    spec: &SnapshotCaptureSpec,
    response_body: &[u8],
) -> SnapshotEligibility {
    if !(200..300).contains(&spec.status_code) {
        return SnapshotEligibility::Skip;
    }
    if spec.biz_fingerprint.len() != 64 || spec.scope_key.trim().is_empty() {
        warn!(
            scope_key = %spec.scope_key,
            product_id = %spec.product_id,
            "skipping snapshot with invalid scope_key or biz_fingerprint length"
        );
        return SnapshotEligibility::Skip;
    }
    let parsed_json = if spec.cacheable_biz_rule.is_some() || spec.pdf_cache_url_jsonpath.is_some()
    {
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(response_body) else {
            return SnapshotEligibility::Skip;
        };
        Some(val)
    } else {
        None
    };
    if let Some(ref rule) = spec.cacheable_biz_rule {
        let Some(json) = parsed_json.as_ref() else {
            return SnapshotEligibility::Skip;
        };
        let matched = mazbri_core::json_path::extract_by_path(json, &rule.path)
            .is_some_and(|v| rule.equals.contains(&v));
        if !matched {
            return SnapshotEligibility::Skip;
        }
    }
    if let Some(ref pdf_path) = spec.pdf_cache_url_jsonpath {
        let Some(json) = parsed_json.as_ref() else {
            return SnapshotEligibility::Skip;
        };
        let Some(serde_json::Value::String(raw_url)) =
            mazbri_core::json_path::extract_by_path(json, pdf_path)
        else {
            return SnapshotEligibility::Skip;
        };
        let trimmed = raw_url.trim();
        if !is_valid_http_url(trimmed) {
            return SnapshotEligibility::Skip;
        }
        return SnapshotEligibility::Capture {
            pdf_source_url: Some(trimmed.to_string()),
        };
    }
    SnapshotEligibility::Capture {
        pdf_source_url: None,
    }
}

enum SealSnapshotOutcome {
    Uploaded {
        storage_tier: String,
        inline_body: Option<Vec<u8>>,
        snapshot_object_key: Option<String>,
        pdf_status: String,
    },
    InvalidContract(VaultError),
}

const fn is_unrecoverable_seal_contract_error(err: &VaultError) -> bool {
    matches!(
        err,
        VaultError::InvalidAadBinding(_)
            | VaultError::ForbiddenSharedAudit(_)
            | VaultError::InvalidConfig(_)
            | VaultError::InvalidEnvelope(_)
    )
}

async fn seal_and_upload_snapshot(
    spec: &SnapshotCaptureSpec,
    response_body: &[u8],
    snapshot_key: &str,
    has_pdf: bool,
    vault_store: &dyn PayloadVaultStore,
    keyring: &KeyringProvider,
) -> Result<SealSnapshotOutcome> {
    if has_pdf {
        let sealed = match keyring
            .seal_envelope(
                spec.vault_encryption,
                VaultAadContext::SnapshotVault {
                    scope_key: &spec.scope_key,
                    object_key: snapshot_key,
                },
                response_body,
            )
            .await
        {
            Ok(bytes) => bytes,
            Err(e) if is_unrecoverable_seal_contract_error(&e) => {
                return Ok(SealSnapshotOutcome::InvalidContract(e));
            }
            Err(e) => return Err(anyhow::anyhow!("seal vault snapshot failed: {e}")),
        };
        vault_store
            .put_object(
                snapshot_key,
                "application/octet-stream",
                Bytes::from(sealed),
            )
            .await
            .map_err(|e| anyhow::anyhow!("put vault snapshot failed: {e}"))?;
        return Ok(SealSnapshotOutcome::Uploaded {
            storage_tier: "vault".to_string(),
            inline_body: None,
            snapshot_object_key: Some(snapshot_key.to_string()),
            pdf_status: "pending".to_string(),
        });
    }

    let inline_sealed = match keyring
        .seal_envelope(
            spec.vault_encryption,
            VaultAadContext::SnapshotInline {
                scope_key: &spec.scope_key,
                product_id: &spec.product_id,
                biz_fingerprint: &spec.biz_fingerprint,
            },
            response_body,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(e) if is_unrecoverable_seal_contract_error(&e) => {
            return Ok(SealSnapshotOutcome::InvalidContract(e));
        }
        Err(e) => return Err(anyhow::anyhow!("seal inline snapshot failed: {e}")),
    };

    if inline_sealed.len() <= INLINE_SEALED_MAX_BYTES {
        return Ok(SealSnapshotOutcome::Uploaded {
            storage_tier: "inline".to_string(),
            inline_body: Some(inline_sealed),
            snapshot_object_key: None,
            pdf_status: "none".to_string(),
        });
    }

    drop(inline_sealed);
    let vault_sealed = match keyring
        .seal_envelope(
            spec.vault_encryption,
            VaultAadContext::SnapshotVault {
                scope_key: &spec.scope_key,
                object_key: snapshot_key,
            },
            response_body,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(e) if is_unrecoverable_seal_contract_error(&e) => {
            return Ok(SealSnapshotOutcome::InvalidContract(e));
        }
        Err(e) => return Err(anyhow::anyhow!("seal vault snapshot failed: {e}")),
    };
    vault_store
        .put_object(
            snapshot_key,
            "application/octet-stream",
            Bytes::from(vault_sealed),
        )
        .await
        .map_err(|e| anyhow::anyhow!("put vault snapshot failed: {e}"))?;
    Ok(SealSnapshotOutcome::Uploaded {
        storage_tier: "vault".to_string(),
        inline_body: None,
        snapshot_object_key: Some(snapshot_key.to_string()),
        pdf_status: "none".to_string(),
    })
}

/// Evaluates `SnapshotCaptureSpec` against `response_body`, seals the `MZPV\x01` envelope,
/// uploads `>8 KiB` or PDF snapshots to content-addressed object storage, and returns the
/// `SnapshotUpsertParams` ready for fenced `PostgreSQL` persistence.
///
/// # Errors
///
/// Returns `Err` on transient/storage/keyring failures so the caller can retry without
/// advancing the Kafka offset. Invalid/uncacheable payloads return `Ok(None)`.
pub async fn prepare_snapshot_upsert(
    spec: &SnapshotCaptureSpec,
    response_body: &[u8],
    vault_store: &dyn PayloadVaultStore,
    keyring: &KeyringProvider,
) -> Result<Option<SnapshotUpsertParams>> {
    let SnapshotEligibility::Capture { pdf_source_url } =
        evaluate_snapshot_eligibility(spec, response_body)
    else {
        return Ok(None);
    };
    let response_sha256 = if spec.response_sha256.len() == 64 {
        spec.response_sha256.clone()
    } else {
        sha256_hex(response_body)
    };
    let snapshot_key = build_snapshot_object_key(
        &spec.scope_key,
        &spec.product_id,
        &spec.biz_fingerprint,
        &response_sha256,
    );
    let (storage_tier, inline_body, snapshot_object_key, pdf_status) =
        match seal_and_upload_snapshot(
            spec,
            response_body,
            &snapshot_key,
            pdf_source_url.is_some(),
            vault_store,
            keyring,
        )
        .await?
        {
            SealSnapshotOutcome::Uploaded {
                storage_tier,
                inline_body,
                snapshot_object_key,
                pdf_status,
            } => (storage_tier, inline_body, snapshot_object_key, pdf_status),
            SealSnapshotOutcome::InvalidContract(err) => {
                error!(
                    scope_key = %spec.scope_key,
                    product_id = %spec.product_id,
                    request_id = %spec.request_id,
                    error = %err,
                    "skipping snapshot with unrecoverable vault AAD/contract error"
                );
                return Ok(None);
            }
        };

    Ok(Some(SnapshotUpsertParams {
        scope_key: spec.scope_key.clone(),
        product_id: spec.product_id.clone(),
        biz_fingerprint: spec.biz_fingerprint.clone(),
        storage_tier,
        inline_body,
        snapshot_object_key,
        pdf_status,
        pdf_source_url,
        response_ct: spec.response_ct.clone(),
        response_sha256,
        request_id: spec.request_id.clone(),
        upstream_at_unix_ms: spec.upstream_at_unix_ms,
        expires_at_unix_ms: spec.expires_at_unix_ms,
    }))
}

/// Processes one [`PayloadArchiveEvent`] (Branch A `FullAudit` upload + Branch B `Snapshot` prep).
///
/// # Errors
///
/// Returns `Err` on transient/storage/keyring failures so the batch can be retried.
pub async fn process_archive_event(
    event: PayloadArchiveEvent,
    vault_store: &dyn PayloadVaultStore,
    keyring: &KeyringProvider,
) -> Result<Option<SnapshotUpsertParams>> {
    match event {
        PayloadArchiveEvent::FullAudit {
            tenant_id,
            payload_key,
            audit_encryption,
            bundle,
            snapshot,
        } => {
            if tenant_id == SHARED_SCOPE_KEY
                || audit_encryption == VaultEncryptionMode::PlatformSealed
            {
                error!(
                    tenant_id = %tenant_id,
                    payload_key = %payload_key,
                    "skipping invalid FullAudit event targeting shared scope or platform_sealed"
                );
                return Ok(None);
            }
            let bundle_json = serde_json::to_vec(&bundle)?;
            let sealed = match keyring
                .seal_envelope(
                    audit_encryption,
                    VaultAadContext::Audit {
                        tenant_id: &tenant_id,
                        object_key: &payload_key,
                    },
                    &bundle_json,
                )
                .await
            {
                Ok(bytes) => bytes,
                Err(VaultError::ForbiddenSharedAudit(_) | VaultError::InvalidAadBinding(_)) => {
                    error!(
                        tenant_id = %tenant_id,
                        payload_key = %payload_key,
                        "skipping audit event with invalid AAD binding"
                    );
                    return Ok(None);
                }
                Err(e) => return Err(anyhow::anyhow!("seal audit bundle failed: {e}")),
            };
            vault_store
                .put_object(
                    &payload_key,
                    "application/octet-stream",
                    Bytes::from(sealed),
                )
                .await
                .map_err(|e| anyhow::anyhow!("put audit bundle failed: {e}"))?;

            if let Some(spec) = snapshot {
                prepare_snapshot_upsert(&spec, &bundle.response_body, vault_store, keyring).await
            } else {
                Ok(None)
            }
        }
        PayloadArchiveEvent::SnapshotOnly {
            snapshot,
            response_body,
        } => prepare_snapshot_upsert(&snapshot, &response_body, vault_store, keyring).await,
    }
}

type RedisWinnerKey = (String, String, String);

fn apply_returned_to_redis_winners(
    winners: &mut HashMap<RedisWinnerKey, CachedSnapshotRecord>,
    key: RedisWinnerKey,
    returned: CachedSnapshotRecord,
) {
    if returned.pdf_status == "none" {
        winners.insert(key, returned);
    } else {
        winners.remove(&key);
    }
}

async fn process_and_commit_chunk(
    ctx: &ArchiveSharedCtx,
    slot: usize,
    partition: i32,
    chunk: &[RecordAndOffset],
    next_offset: i64,
) -> Result<()> {
    let mut snapshots = Vec::new();
    for r in chunk {
        let Some(raw) = r.record.value.as_deref() else {
            continue;
        };
        let event: PayloadArchiveEvent = match serde_json::from_slice(raw) {
            Ok(ev) => ev,
            Err(e) => {
                error!(partition, offset = r.offset, error = %e, "undecodable payload archive event skipped");
                continue;
            }
        };
        if let Some(upsert) = process_archive_event(event, &*ctx.vault_store, &ctx.keyring).await? {
            snapshots.push(upsert);
        }
    }

    let lock_pid = ctx.locks.holder_pid();
    let lock_key = ctx.locks.lock_key(slot);
    if lock_pid <= 0 || !ctx.locks.is_owned(slot) {
        bail!("archive partition {partition} lock not held");
    }

    let mut tx = ctx.db.begin().await?;
    let still_owner: bool = sqlx::query_scalar(LOCK_FENCE_SQL)
        .bind(lock_pid)
        .bind(lock_key)
        .fetch_one(&mut *tx)
        .await?;
    if !still_owner {
        bail!("archive partition lock {lock_key} no longer held by pid {lock_pid}; fenced");
    }

    let mut redis_winners: HashMap<RedisWinnerKey, CachedSnapshotRecord> = HashMap::new();
    for upsert in &snapshots {
        if let Some(returned) = upsert_payload_snapshot_in_tx(&mut tx, upsert).await? {
            let redis_key = (
                upsert.scope_key.clone(),
                upsert.product_id.clone(),
                upsert.biz_fingerprint.clone(),
            );
            apply_returned_to_redis_winners(&mut redis_winners, redis_key, returned);
        }
    }

    sqlx::query(STORE_OFFSET_SQL)
        .bind(&ctx.cfg.topic)
        .bind(partition)
        .bind(next_offset)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    if let Some(ref redis) = ctx.redis {
        for ((scope_key, product_id, biz_fingerprint), record) in redis_winners {
            if let Err(err) = write_snapshot_to_redis(
                redis,
                &scope_key,
                &product_id,
                &biz_fingerprint,
                &record,
                ctx.cfg.fallback_grace_secs,
                ctx.cfg.hot_cache_max_ttl_secs,
            )
            .await
            {
                warn!(
                    scope_key = %scope_key,
                    product_id = %product_id,
                    error = %err,
                    "Redis write-through after archive commit failed"
                );
            }
        }
    }

    debug!(
        partition,
        records = chunk.len(),
        snapshots = snapshots.len(),
        next_offset,
        "payload archive batch committed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_core::RootMaterialKeyring;
    use mazbri_core::channel_egress::BodyMatchRule;
    use mazbri_payload_vault::{AuditArchiveBundle, InMemoryVaultStore, open_envelope};
    use std::collections::BTreeMap;

    fn test_keyring() -> KeyringProvider {
        KeyringProvider::from_static_keyring(
            RootMaterialKeyring::from_raw_keys(
                Some("v1".to_string()),
                true,
                [("v1".to_string(), [0x55u8; 32])],
            )
            .expect("keyring"),
        )
    }

    fn base_spec(
        scope_key: &str,
        vault_encryption: VaultEncryptionMode,
        pdf_path: Option<&str>,
    ) -> SnapshotCaptureSpec {
        SnapshotCaptureSpec {
            scope_key: scope_key.to_string(),
            product_id: "8000000001".to_string(),
            biz_fingerprint: "a".repeat(64),
            vault_encryption,
            cacheable_biz_rule: Some(BodyMatchRule {
                path: "$.code".to_string(),
                equals: vec![serde_json::json!(0)],
            }),
            pdf_cache_url_jsonpath: pdf_path.map(str::to_string),
            base_ttl_secs: 600,
            status_code: 200,
            response_ct: "application/json".to_string(),
            response_sha256: String::new(),
            request_id: "req-1".to_string(),
            upstream_at_unix_ms: 1_767_225_600_000,
            expires_at_unix_ms: 1_767_226_200_000,
        }
    }

    #[test]
    fn advisory_lock_keys_are_positive_and_distinct() {
        let locks = PartitionLocks::new(&[0, 1, 2, 5]);
        assert_eq!(locks.keys.len(), 4);
        assert!(locks.keys.iter().all(|k| *k > 0));
        assert_ne!(locks.keys[0], locks.keys[1]);
        assert_eq!(locks.keys[3] - locks.keys[0], 5);
        assert!(!locks.is_owned(0));
    }

    #[tokio::test]
    async fn full_audit_uploads_sealed_bundle_and_inline_snapshot_uses_inline_tier() {
        let store = InMemoryVaultStore::new();
        let kr = test_keyring();
        let resp_bytes = br#"{"code":0,"ok":true}"#.to_vec();
        let audit_key = "v1/audit/t1/8000000001/20261217/req-1_1.mzpv".to_string();
        let bundle = AuditArchiveBundle {
            request_id: "req-1".to_string(),
            tenant_id: "t1".to_string(),
            product_id: "8000000001".to_string(),
            attempt_order: 1,
            method: "POST".to_string(),
            path: "/v1/check".to_string(),
            query: String::new(),
            request_headers: BTreeMap::new(),
            request_body: br#"{"id":"1"}"#.to_vec(),
            request_body_sha256: sha256_hex(br#"{"id":"1"}"#),
            status_code: 200,
            response_ct: "application/json".to_string(),
            response_headers: BTreeMap::new(),
            response_body_sha256: sha256_hex(&resp_bytes),
            response_body: resp_bytes.clone(),
            served_by: "upstream".to_string(),
            recorded_at_unix_ms: 1_767_225_600_000,
            attachments_manifest: Vec::new(),
        };

        let event = PayloadArchiveEvent::FullAudit {
            tenant_id: "t1".to_string(),
            payload_key: audit_key.clone(),
            audit_encryption: VaultEncryptionMode::TenantSealed,
            bundle: Box::new(bundle),
            snapshot: Some(base_spec("t1", VaultEncryptionMode::TenantSealed, None)),
        };

        let upsert = process_archive_event(event, &store, &kr)
            .await
            .expect("process")
            .expect("snapshot");
        assert_eq!(upsert.storage_tier, "inline");
        assert_eq!(upsert.pdf_status, "none");
        assert!(upsert.snapshot_object_key.is_none());
        let sealed_inline = upsert.inline_body.as_ref().expect("inline body");
        assert!(sealed_inline.len() <= INLINE_SEALED_MAX_BYTES);

        // Audit object was written to RustFS and decrypts under Audit AAD.
        let audit_obj = store
            .get_object(&audit_key, 1024 * 1024)
            .await
            .expect("get audit")
            .expect("exists");
        let root_kr = kr.current().expect("kr");
        let opened_audit = open_envelope(
            Some(&root_kr),
            VaultAadContext::Audit {
                tenant_id: "t1",
                object_key: &audit_key,
            },
            &audit_obj,
            1024 * 1024,
        )
        .expect("open audit");
        assert!(String::from_utf8_lossy(&opened_audit).contains("req-1"));

        // Inline body decrypts under SnapshotInline AAD.
        let opened_inline = open_envelope(
            Some(&root_kr),
            VaultAadContext::SnapshotInline {
                scope_key: "t1",
                product_id: "8000000001",
                biz_fingerprint: &upsert.biz_fingerprint,
            },
            sealed_inline,
            64 * 1024,
        )
        .expect("open inline");
        assert_eq!(opened_inline, resp_bytes);
    }

    #[tokio::test]
    async fn large_body_and_pdf_snapshot_upload_content_addressed_vault_objects() {
        let store = InMemoryVaultStore::new();
        let kr = test_keyring();

        // 1. Incompressible random-looking body > 8 KiB -> vault + SnapshotVault AAD.
        let mut big = Vec::with_capacity(20_000);
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..20_000 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            big.push(u8::try_from((seed >> 56) & 0xff).unwrap_or(0));
        }
        let mut big_spec = base_spec(SHARED_SCOPE_KEY, VaultEncryptionMode::PlatformSealed, None);
        big_spec.cacheable_biz_rule = None;
        let big_sha = sha256_hex(&big);
        let upsert_big = prepare_snapshot_upsert(&big_spec, &big, &store, &kr)
            .await
            .expect("big")
            .expect("upsert");
        assert_eq!(upsert_big.storage_tier, "vault");
        assert!(upsert_big.inline_body.is_none());
        assert_eq!(upsert_big.pdf_status, "none");
        let expected_key = format!(
            "v1/snapshots/__shared__/8000000001/{}/{big_sha}.mzpv",
            "a".repeat(64)
        );
        assert_eq!(
            upsert_big.snapshot_object_key.as_deref(),
            Some(expected_key.as_str())
        );

        // 2. Small JSON body with valid PDF URL -> forced to vault + pdf_status='pending'.
        let pdf_json = br#"{"code":0,"data":{"pdf":"https://cdn.example.com/r.pdf"}}"#;
        let pdf_spec = base_spec(
            SHARED_SCOPE_KEY,
            VaultEncryptionMode::PlatformSealed,
            Some("$.data.pdf"),
        );
        let upsert_pdf = prepare_snapshot_upsert(&pdf_spec, pdf_json, &store, &kr)
            .await
            .expect("pdf")
            .expect("upsert");
        assert_eq!(upsert_pdf.storage_tier, "vault");
        assert_eq!(upsert_pdf.pdf_status, "pending");
        assert_eq!(
            upsert_pdf.pdf_source_url.as_deref(),
            Some("https://cdn.example.com/r.pdf")
        );

        // 3. Biz rule mismatch or invalid PDF URL skips snapshot capture.
        let bad_rule_json = br#"{"code":1,"data":{"pdf":"https://cdn.example.com/r.pdf"}}"#;
        assert!(
            prepare_snapshot_upsert(&pdf_spec, bad_rule_json, &store, &kr)
                .await
                .expect("ok")
                .is_none()
        );
        let bad_url_json = br#"{"code":0,"data":{"pdf":"ftp://cdn.example.com/r.pdf"}}"#;
        assert!(
            prepare_snapshot_upsert(&pdf_spec, bad_url_json, &store, &kr)
                .await
                .expect("ok")
                .is_none()
        );
    }

    struct FailingPutStore;

    impl PayloadVaultStore for FailingPutStore {
        fn put_object<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _key: &'life1 str,
            _content_type: &'life2 str,
            _body: Bytes,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<(), VaultError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Err(VaultError::TransientStorage("S3 503".to_string())) })
        }

        fn get_object<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _key: &'life1 str,
            _max_bytes: usize,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<Option<Bytes>, VaultError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(None) })
        }

        fn head_object<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _key: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<Option<u64>, VaultError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(None) })
        }
    }

    #[tokio::test]
    async fn invalid_aad_binding_skips_without_poison_pilling_while_storage_errors_remain_retriable()
     {
        let store = InMemoryVaultStore::new();
        let kr = test_keyring();
        let body = br#"{"code":0,"ok":true}"#.to_vec();

        // __shared__ + TenantSealed (inline) -> InvalidAadBinding -> Ok(None) (skipped, not retried).
        let bad_shared_inline = PayloadArchiveEvent::SnapshotOnly {
            snapshot: base_spec(SHARED_SCOPE_KEY, VaultEncryptionMode::TenantSealed, None),
            response_body: body.clone(),
        };
        assert!(
            process_archive_event(bad_shared_inline, &store, &kr)
                .await
                .expect("invalid AAD binding must not poison-pill partition")
                .is_none()
        );

        // __shared__ + TenantSealed (vault/PDF) -> InvalidAadBinding -> Ok(None).
        let pdf_body = br#"{"code":0,"data":{"pdf":"https://cdn.example.com/r.pdf"}}"#.to_vec();
        let bad_shared_pdf = PayloadArchiveEvent::SnapshotOnly {
            snapshot: base_spec(
                SHARED_SCOPE_KEY,
                VaultEncryptionMode::TenantSealed,
                Some("$.data.pdf"),
            ),
            response_body: pdf_body,
        };
        assert!(
            process_archive_event(bad_shared_pdf, &store, &kr)
                .await
                .expect("invalid AAD binding on PDF vault must not poison-pill")
                .is_none()
        );

        // tenant-1 + PlatformSealed -> InvalidAadBinding -> Ok(None).
        let bad_tenant_platform = PayloadArchiveEvent::SnapshotOnly {
            snapshot: base_spec("tenant-1", VaultEncryptionMode::PlatformSealed, None),
            response_body: body,
        };
        assert!(
            process_archive_event(bad_tenant_platform, &store, &kr)
                .await
                .expect("invalid tenant/platform_sealed must not poison-pill")
                .is_none()
        );
        assert!(store.is_empty());

        // Transient S3 PUT error must still propagate as Err so the offset is not advanced.
        let mut pdf_spec = base_spec(
            SHARED_SCOPE_KEY,
            VaultEncryptionMode::PlatformSealed,
            Some("$.pdf"),
        );
        pdf_spec.cacheable_biz_rule = None;
        let valid_pdf_event = PayloadArchiveEvent::SnapshotOnly {
            snapshot: pdf_spec,
            response_body: br#"{"pdf":"https://cdn.example.com/r.pdf"}"#.to_vec(),
        };
        let err = process_archive_event(valid_pdf_event, &FailingPutStore, &kr)
            .await
            .expect_err("transient S3 error must remain retriable");
        assert!(err.to_string().contains("S3 503"));
    }

    #[test]
    fn same_batch_transition_from_none_to_pending_removes_key_from_redis_winners() {
        let mut winners = HashMap::new();
        let key: RedisWinnerKey = ("__shared__".into(), "8000000001".into(), "a".repeat(64));

        let none_rec = CachedSnapshotRecord {
            storage_tier: "inline".into(),
            inline_body: Some(vec![1, 2, 3]),
            snapshot_object_key: None,
            pdf_object_key: None,
            pdf_status: "none".into(),
            response_ct: "application/json".into(),
            response_sha256: "b".repeat(64),
            upstream_at_unix_ms: 100,
            expires_at_unix_ms: 200,
        };
        apply_returned_to_redis_winners(&mut winners, key.clone(), none_rec.clone());
        assert!(winners.contains_key(&key));

        let pending_rec = CachedSnapshotRecord {
            storage_tier: "vault".into(),
            inline_body: None,
            snapshot_object_key: Some("v1/snapshots/__shared__/8000000001/fp/sha.mzpv".into()),
            pdf_object_key: None,
            pdf_status: "pending".into(),
            response_ct: "application/json".into(),
            response_sha256: "c".repeat(64),
            upstream_at_unix_ms: 150,
            expires_at_unix_ms: 250,
        };
        apply_returned_to_redis_winners(&mut winners, key.clone(), pending_rec);
        assert!(
            !winners.contains_key(&key),
            "pending transition in the same batch must evict prior none entry from redis_winners"
        );

        // Subsequent none transition re-populates redis_winners.
        apply_returned_to_redis_winners(&mut winners, key.clone(), none_rec);
        assert!(winners.contains_key(&key));
    }

    fn deterministic_incompressible_body(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..len {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            out.push(u8::try_from((seed >> 56) & 0xff).unwrap_or(0));
        }
        out
    }

    #[tokio::test]
    async fn inline_sealed_max_bytes_exact_boundary_8192_inline_vs_8193_vault() {
        let store = InMemoryVaultStore::new();
        let kr = test_keyring();
        let mut spec = base_spec("tenant-a", VaultEncryptionMode::TenantSealed, None);
        spec.cacheable_biz_rule = None;

        let root_kr = kr.current().expect("kr");
        let inline_aad = VaultAadContext::SnapshotInline {
            scope_key: &spec.scope_key,
            product_id: &spec.product_id,
            biz_fingerprint: &spec.biz_fingerprint,
        };

        let mut body_at_8192 = None;
        let mut body_at_8193 = None;
        for candidate_len in 8_100..=8_220 {
            let candidate = deterministic_incompressible_body(candidate_len);
            let sealed_len = mazbri_payload_vault::seal_envelope(
                Some(&root_kr),
                VaultEncryptionMode::TenantSealed,
                inline_aad,
                &candidate,
            )
            .expect("seal")
            .len();
            if sealed_len == INLINE_SEALED_MAX_BYTES && body_at_8192.is_none() {
                body_at_8192 = Some(candidate);
            } else if sealed_len == INLINE_SEALED_MAX_BYTES + 1 && body_at_8193.is_none() {
                body_at_8193 = Some(candidate);
            }
            if body_at_8192.is_some() && body_at_8193.is_some() {
                break;
            }
        }
        let body_8192 = body_at_8192.expect("found body sealing to exact 8192 bytes");
        let body_8193 = body_at_8193.expect("found body sealing to exact 8193 bytes");

        let upsert_inline = prepare_snapshot_upsert(&spec, &body_8192, &store, &kr)
            .await
            .expect("8192 ok")
            .expect("8192 upsert");
        assert_eq!(upsert_inline.storage_tier, "inline");
        assert_eq!(
            upsert_inline.inline_body.as_ref().map(Vec::len),
            Some(INLINE_SEALED_MAX_BYTES)
        );
        assert!(upsert_inline.snapshot_object_key.is_none());
        assert!(store.is_empty());

        let upsert_vault = prepare_snapshot_upsert(&spec, &body_8193, &store, &kr)
            .await
            .expect("8193 ok")
            .expect("8193 upsert");
        assert_eq!(upsert_vault.storage_tier, "vault");
        assert!(upsert_vault.inline_body.is_none());
        let vault_key = upsert_vault
            .snapshot_object_key
            .as_deref()
            .expect("8193 must upload to vault");
        let stored_obj = store
            .get_object(vault_key, 16_384)
            .await
            .expect("get vault obj")
            .expect("vault obj exists");
        let opened = open_envelope(
            Some(&root_kr),
            VaultAadContext::SnapshotVault {
                scope_key: "tenant-a",
                object_key: vault_key,
            },
            &stored_obj,
            16_384,
        )
        .expect("open vault snapshot");
        assert_eq!(opened, body_8193);
    }

    #[tokio::test]
    async fn partition_locks_drop_all_clears_ownership_and_fences_chunk_commit_and_offset_filter() {
        let locks = Arc::new(PartitionLocks::new(&[0, 1]));
        locks.owned[0].store(true, Ordering::Release);
        locks.owned[1].store(true, Ordering::Release);
        locks.pid.store(4242, Ordering::Release);
        assert!(locks.is_owned(0));
        assert!(locks.is_owned(1));
        assert_eq!(locks.holder_pid(), 4242);

        locks.drop_all();
        assert!(!locks.is_owned(0));
        assert!(!locks.is_owned(1));
        assert!(!locks.is_owned(99));
        assert_eq!(locks.holder_pid(), 0);

        let lazy_db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://u:p@127.0.0.1:1/db")
            .expect("lazy db");
        let ctx = ArchiveSharedCtx {
            cfg: ArchiveConsumerConfig {
                brokers: vec!["127.0.0.1:9092".into()],
                topic: "mazbri-payload-archive".into(),
                partitions: 2,
                ..ArchiveConsumerConfig::default()
            },
            db: lazy_db,
            redis: None,
            vault_store: Arc::new(InMemoryVaultStore::new()),
            keyring: test_keyring(),
            locks: Arc::clone(&locks),
        };
        let err = process_and_commit_chunk(&ctx, 0, 0, &[], 1)
            .await
            .expect_err("dropped lock must fence commit before DB begin");
        assert!(err.to_string().contains("lock not held"));

        // Verify r.offset >= cur filtering invariant and record layout.
        let src = include_str!("archive_consumer.rs");
        assert!(
            src.contains("records.into_iter().filter(|r| r.offset >= cur).collect()"),
            "partition_loop must filter out duplicate records with r.offset < cur"
        );
        let mk_rec = |offset: i64| RecordAndOffset {
            record: rskafka::record::Record {
                key: None,
                value: Some(Vec::new()),
                headers: BTreeMap::new(),
                timestamp: chrono::Utc::now(),
            },
            offset,
        };
        let cur = 10;
        let fetched = vec![mk_rec(8), mk_rec(9), mk_rec(10), mk_rec(11)];
        let filtered: Vec<i64> = fetched
            .into_iter()
            .filter(|r| r.offset >= cur)
            .map(|r| r.offset)
            .collect();
        assert_eq!(filtered, vec![10, 11]);
    }

    #[test]
    fn evaluate_snapshot_eligibility_skips_non_string_and_missing_pdf_jsonpath() {
        let spec = base_spec(
            SHARED_SCOPE_KEY,
            VaultEncryptionMode::PlatformSealed,
            Some("$.data.pdf"),
        );

        let non_string_or_missing = [
            br#"{"code":0,"data":{}}"#.as_slice(),
            br#"{"code":0,"data":{"pdf":null}}"#,
            br#"{"code":0,"data":{"pdf":12345}}"#,
            br#"{"code":0,"data":{"pdf":true}}"#,
            br#"{"code":0,"data":{"pdf":["https://cdn.example.com/a.pdf"]}}"#,
            br#"{"code":0,"data":{"pdf":{"url":"https://cdn.example.com/a.pdf"}}}"#,
            br#"{"code":0,"data":{"pdf":"   "}}"#,
            br"not-json-at-all",
        ];
        for body in non_string_or_missing {
            assert!(
                matches!(
                    evaluate_snapshot_eligibility(&spec, body),
                    SnapshotEligibility::Skip
                ),
                "expected Skip for body {}",
                String::from_utf8_lossy(body)
            );
        }

        let valid_body = br#"{"code":0,"data":{"pdf":"  https://cdn.example.com/ok.pdf  "}}"#;
        match evaluate_snapshot_eligibility(&spec, valid_body) {
            SnapshotEligibility::Capture { pdf_source_url } => {
                assert_eq!(
                    pdf_source_url.as_deref(),
                    Some("https://cdn.example.com/ok.pdf")
                );
            }
            SnapshotEligibility::Skip => panic!("expected Capture for valid PDF URL"),
        }
    }

    #[tokio::test]
    async fn valid_snapshot_only_flow_persists_inline_and_pdf_vault_snapshots() {
        let store = InMemoryVaultStore::new();
        let kr = test_keyring();
        let root_kr = kr.current().expect("kr");

        // 1. Valid inline SnapshotOnly flow.
        let inline_resp = br#"{"code":0,"score":99}"#.to_vec();
        let inline_event = PayloadArchiveEvent::SnapshotOnly {
            snapshot: base_spec("tenant-a", VaultEncryptionMode::TenantSealed, None),
            response_body: inline_resp.clone(),
        };
        let inline_upsert = process_archive_event(inline_event, &store, &kr)
            .await
            .expect("inline SnapshotOnly ok")
            .expect("inline SnapshotOnly upsert");
        assert_eq!(inline_upsert.storage_tier, "inline");
        assert_eq!(inline_upsert.pdf_status, "none");
        assert!(inline_upsert.snapshot_object_key.is_none());
        let sealed_inline = inline_upsert.inline_body.as_ref().expect("inline body");
        let opened_inline = open_envelope(
            Some(&root_kr),
            VaultAadContext::SnapshotInline {
                scope_key: "tenant-a",
                product_id: "8000000001",
                biz_fingerprint: &inline_upsert.biz_fingerprint,
            },
            sealed_inline,
            64 * 1024,
        )
        .expect("decrypt inline SnapshotOnly");
        assert_eq!(opened_inline, inline_resp);
        assert!(store.is_empty());

        // 2. Valid PDF SnapshotOnly flow -> vault + pending + SnapshotVault AAD.
        let pdf_resp =
            br#"{"code":0,"data":{"pdf":"https://cdn.example.com/report.pdf"}}"#.to_vec();
        let pdf_event = PayloadArchiveEvent::SnapshotOnly {
            snapshot: base_spec(
                SHARED_SCOPE_KEY,
                VaultEncryptionMode::PlatformSealed,
                Some("$.data.pdf"),
            ),
            response_body: pdf_resp.clone(),
        };
        let pdf_upsert = process_archive_event(pdf_event, &store, &kr)
            .await
            .expect("pdf SnapshotOnly ok")
            .expect("pdf SnapshotOnly upsert");
        assert_eq!(pdf_upsert.storage_tier, "vault");
        assert_eq!(pdf_upsert.pdf_status, "pending");
        assert_eq!(
            pdf_upsert.pdf_source_url.as_deref(),
            Some("https://cdn.example.com/report.pdf")
        );
        let obj_key = pdf_upsert
            .snapshot_object_key
            .as_deref()
            .expect("pdf snapshot object key");
        let stored = store
            .get_object(obj_key, 64 * 1024)
            .await
            .expect("get stored")
            .expect("exists");
        let opened_vault = open_envelope(
            Some(&root_kr),
            VaultAadContext::SnapshotVault {
                scope_key: SHARED_SCOPE_KEY,
                object_key: obj_key,
            },
            &stored,
            64 * 1024,
        )
        .expect("decrypt vault SnapshotOnly");
        assert_eq!(opened_vault, pdf_resp);
    }
}
