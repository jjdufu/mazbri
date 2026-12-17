use crate::charge_publisher::BillingChargePublisher;
use crate::error::BillingError;
use crate::metrics::{attach_chunked_direct_charge_links, record_charge_lag_for_event};
use crate::repository::transactions::{DirectChargeItem, direct_charge_tenant_groups_in_tx};
use crate::rollup::DEFAULT_DEDUP_RETENTION_DAYS;
use crate::service::ServedBy;
use crate::types::QueueConfig;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mazbri_core::num::SaturatingFrom;
use rust_decimal::Decimal;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep};
use tracing::{Instrument, debug, error, info, warn};
use uuid::Uuid;

const CLAIM_PENDING_OUTBOX_SQL: &str = r"
WITH claimed AS (
    SELECT id
    FROM usage_outbox
    WHERE status IN ('pending', 'failed')
      AND next_attempt_at <= NOW()
    ORDER BY created_at ASC
    LIMIT $1
    FOR UPDATE SKIP LOCKED
)
UPDATE usage_outbox o
SET status = 'processing',
    lease_seq = o.lease_seq + 1,
    updated_at = NOW()
FROM claimed
WHERE o.id = claimed.id
RETURNING
    o.id, o.event_id, o.request_id, o.tenant_id, o.account_id, o.product_id,
    o.api_endpoint, o.http_method, o.response_status, o.request_size,
    o.response_size, o.billing_service_duration_ms, o.unit_price,
    o.billable_units, o.billable_amount, o.billing_code, o.trace_parent,
    o.served_by, o.saved_upstream_cost,
    o.lease_seq, o.created_at
";

const FENCE_OUTBOX_ROWS_SQL: &str = r"SELECT o.id
FROM usage_outbox o, UNNEST($1::bigint[], $2::bigint[]) AS u(id, seq)
WHERE o.id = u.id AND o.status = 'processing' AND o.lease_seq = u.seq
FOR UPDATE OF o";

const MARK_OUTBOX_PROCESSED_SQL: &str = r"UPDATE usage_outbox o
SET status = 'processed', processed_at = NOW(), error_message = NULL
FROM UNNEST($1::bigint[], $2::bigint[]) AS u(id, seq)
WHERE o.id = u.id AND o.status = 'processing' AND o.lease_seq = u.seq";

const MARK_OUTBOX_REJECTED_DEAD_LETTER_SQL: &str = r"UPDATE usage_outbox o
SET status = 'dead_letter',
    error_message = u.err_msg,
    updated_at = NOW()
FROM UNNEST($1::bigint[], $2::bigint[], $3::text[]) AS u(id, seq, err_msg)
WHERE o.id = u.id AND o.status = 'processing' AND o.lease_seq = u.seq";

const MARK_OUTBOX_FAILED_LOCK_SQL: &str = "SELECT retry_count FROM usage_outbox \
     WHERE id = $1 AND status = 'processing' AND lease_seq = $2 FOR UPDATE";

const MARK_OUTBOX_DEAD_LETTER_SQL: &str = r"
UPDATE usage_outbox
SET status = 'dead_letter',
    retry_count = retry_count + 1,
    error_message = $2
WHERE id = $1 AND status = 'processing' AND lease_seq = $3
";

const MARK_OUTBOX_RETRY_SQL: &str = r"
UPDATE usage_outbox
SET status = 'failed',
    retry_count = retry_count + 1,
    next_attempt_at = $2,
    error_message = $3
WHERE id = $1 AND status = 'processing' AND lease_seq = $4
";

struct TaskState {
    handles: Vec<JoinHandle<()>>,
    shutdown_tx: Option<watch::Sender<bool>>,
}

impl TaskState {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
            shutdown_tx: None,
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct UsageOutboxItem {
    id: i64,
    event_id: Uuid,
    request_id: String,
    tenant_id: Uuid,
    account_id: Option<Uuid>,
    product_id: Option<String>,
    api_endpoint: String,
    http_method: String,
    response_status: i32,
    request_size: i64,
    response_size: i64,
    billing_service_duration_ms: i32,
    unit_price: Decimal,
    billable_units: i64,
    billable_amount: Decimal,
    billing_code: Option<i16>,
    trace_parent: Option<String>,
    served_by: String,
    saved_upstream_cost: Decimal,
    lease_seq: i64,
    created_at: DateTime<Utc>,
}

pub struct UsageOutboxWorker {
    db: PgPool,
    config: QueueConfig,
    dedup_retention_days: i32,
    charge_publisher: Option<BillingChargePublisher>,
    running: Arc<AtomicBool>,
    task_state: Arc<Mutex<TaskState>>,
}

impl UsageOutboxWorker {
    #[must_use]
    pub fn with_config(db: PgPool, config: QueueConfig) -> Self {
        Self {
            db,
            config: config.sanitized(),
            dedup_retention_days: DEFAULT_DEDUP_RETENTION_DAYS,
            charge_publisher: None,
            running: Arc::new(AtomicBool::new(false)),
            task_state: Arc::new(Mutex::new(TaskState::new())),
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

    pub async fn start(&self) {
        if self.running.load(Ordering::Acquire) {
            info!("UsageOutboxWorker already running");
            return;
        }
        self.running.store(true, Ordering::Release);
        let (shutdown_tx, _) = watch::channel(false);
        let loops = self.config.worker_loops;
        info!(
            batch_size = self.config.batch_size,
            max_concurrency = self.config.max_concurrency,
            worker_loops = loops,
            idle_poll_ms = self.config.idle_poll_ms,
            stale_processing_secs = self.config.stale_processing_secs,
            dedup_retention_days = self.dedup_retention_days,
            "UsageOutboxWorker starting (continuous direct-charge drain)"
        );

        let mut handles = Vec::with_capacity(loops);
        for loop_id in 0..loops {
            let ctx = OutboxLoopContext {
                db: self.db.clone(),
                config: self.config.clone(),
                dedup_retention_days: self.dedup_retention_days,
                charge_publisher: self.charge_publisher.clone(),
                running: self.running.clone(),
            };
            let mut shutdown_rx = shutdown_tx.subscribe();
            handles.push(tokio::spawn(async move {
                run_outbox_loop(loop_id, ctx, &mut shutdown_rx).await;
            }));
        }

        let mut task_state = self.task_state.lock().await;
        task_state.handles = handles;
        task_state.shutdown_tx = Some(shutdown_tx);
    }

    pub async fn stop(&self) {
        let shutdown_tx = self.task_state.lock().await.shutdown_tx.take();
        if let Some(tx) = shutdown_tx {
            let _ = tx.send(true);
            info!("UsageOutboxWorker shutdown signal sent");
        }
        self.running.store(false, Ordering::Release);
        let handles = {
            let mut task_state = self.task_state.lock().await;
            std::mem::take(&mut task_state.handles)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn shutdown(self, timeout: Duration) -> Result<(), tokio::time::error::Elapsed> {
        let stop_fut = self.stop();
        tokio::time::timeout(timeout, stop_fut).await
    }
}

struct OutboxLoopContext {
    db: PgPool,
    config: QueueConfig,
    dedup_retention_days: i32,
    charge_publisher: Option<BillingChargePublisher>,
    running: Arc<AtomicBool>,
}

async fn run_outbox_loop(
    loop_id: usize,
    ctx: OutboxLoopContext,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let idle = Duration::from_millis(ctx.config.idle_poll_ms);
    let mut reclaim_ticker = Instant::now()
        .checked_sub(Duration::from_secs(ctx.config.stale_processing_secs))
        .unwrap_or_else(Instant::now);

    loop {
        if !ctx.running.load(Ordering::Relaxed) || *shutdown_rx.borrow() {
            break;
        }

        if reclaim_ticker.elapsed() >= Duration::from_secs(ctx.config.stale_processing_secs) {
            if let Err(error) =
                reclaim_stale_outbox(&ctx.db, ctx.config.stale_processing_secs).await
            {
                warn!(loop_id, error = %error, "outbox stale reclaim failed");
            }
            reclaim_ticker = Instant::now();
        }

        let batch_result = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            result = process_batch(&ctx) => result,
        };

        match batch_result {
            Ok(0) => {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    () = sleep(idle) => {}
                }
            }
            Ok(n) => {
                debug!(loop_id, processed = n, "outbox batch drained");
            }
            Err(error) => {
                error!(loop_id, error = %error, "UsageOutboxWorker batch error");
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    () = sleep(idle) => {}
                }
            }
        }
    }
    info!(loop_id, "UsageOutboxWorker loop stopped");
}

async fn reclaim_stale_outbox(db: &PgPool, stale_secs: u64) -> Result<u64, BillingError> {
    let result = sqlx::query(
        r"
        UPDATE usage_outbox
        SET status = 'pending',
            error_message = COALESCE(error_message, 'reclaimed stale processing')
        WHERE status = 'processing'
          AND updated_at < NOW() - ($1::double precision * INTERVAL '1 second')
        ",
    )
    .bind(mazbri_core::num::u64_to_f64(stale_secs))
    .execute(db)
    .await?;
    let n = result.rows_affected();
    if n > 0 {
        warn!(
            reclaimed = n,
            stale_secs, "reclaimed stale usage_outbox processing rows"
        );
    }
    Ok(n)
}

async fn process_batch(ctx: &OutboxLoopContext) -> Result<usize, BillingError> {
    let items = fetch_pending(&ctx.db, ctx.config.batch_size).await?;
    if items.is_empty() {
        return Ok(0);
    }
    let batch_len = items.len();
    let started = Instant::now();
    let batch_span =
        tracing::info_span!(parent: None, "billing.direct_charge_batch", batch = batch_len);
    let traceparents: Vec<&str> = items
        .iter()
        .filter_map(|item| item.trace_parent.as_deref())
        .collect();
    attach_chunked_direct_charge_links(&batch_span, &traceparents, batch_len);
    let debug_trace_ids = tracing::enabled!(tracing::Level::DEBUG)
        .then(|| mazbri_core::trace_spans::linked_trace_ids(traceparents.iter().copied()));
    let (ok_count, fail_count) = process_batch_items(ctx, items)
        .instrument(batch_span)
        .await?;
    let elapsed_ms = u64::saturating_from(started.elapsed().as_millis());
    info!(
        batch = batch_len,
        success = ok_count,
        failed = fail_count,
        elapsed_ms,
        "usage_outbox batch done"
    );
    if let Some(linked_trace_ids) = debug_trace_ids {
        debug!(
            batch = batch_len,
            linked_trace_ids, "usage_outbox batch linked traces"
        );
    }
    Ok(batch_len)
}

async fn fetch_pending(db: &PgPool, limit: i32) -> Result<Vec<UsageOutboxItem>, BillingError> {
    let rows = sqlx::query_as::<_, UsageOutboxItem>(CLAIM_PENDING_OUTBOX_SQL)
        .bind(i64::from(limit))
        .fetch_all(db)
        .await?;
    Ok(rows)
}

fn to_direct_charge_item(item: &UsageOutboxItem) -> DirectChargeItem {
    DirectChargeItem {
        event_id: item.event_id,
        request_id: item.request_id.clone(),
        tenant_id: item.tenant_id,
        product_id: item.product_id.clone(),
        api_endpoint: item.api_endpoint.clone(),
        http_method: item.http_method.clone(),
        response_status: item.response_status,
        request_size: item.request_size,
        response_size: item.response_size,
        billing_service_duration_ms: item.billing_service_duration_ms,
        unit_price: item.unit_price,
        billable_units: item.billable_units.max(0),
        billable_amount: item.billable_amount,
        billing_code: item.billing_code,
        trace_parent: item.trace_parent.clone(),
        fallback_enqueued_at: item.created_at,
        served_by: ServedBy::parse_lossy(&item.served_by),
        saved_upstream_cost: item.saved_upstream_cost,
    }
}

struct OutboxTxResult {
    processed_count: usize,
    newly_charged: Vec<(Uuid, DateTime<Utc>)>,
    failed_items: Vec<(UsageOutboxItem, Option<Uuid>, String)>,
}

async fn run_outbox_direct_charge_tx(
    ctx: &OutboxLoopContext,
    ready: &[UsageOutboxItem],
) -> Result<OutboxTxResult, BillingError> {
    let mut tx = ctx.db.begin().await?;
    sqlx::raw_sql("SET LOCAL synchronous_commit = off")
        .execute(&mut *tx)
        .await?;
    let outbox_ids: Vec<i64> = ready.iter().map(|i| i.id).collect();
    let lease_seqs: Vec<i64> = ready.iter().map(|i| i.lease_seq).collect();
    let fenced_ids: Vec<i64> = sqlx::query_scalar(FENCE_OUTBOX_ROWS_SQL)
        .bind(&outbox_ids)
        .bind(&lease_seqs)
        .fetch_all(&mut *tx)
        .await?;
    let fenced_set: HashSet<i64> = fenced_ids.into_iter().collect();
    let fenced_items: Vec<&UsageOutboxItem> = ready
        .iter()
        .filter(|i| fenced_set.contains(&i.id))
        .collect();
    if fenced_items.is_empty() {
        tx.commit().await?;
        return Ok(OutboxTxResult {
            processed_count: 0,
            newly_charged: Vec::new(),
            failed_items: Vec::new(),
        });
    }

    let charge_items: Vec<DirectChargeItem> = fenced_items
        .iter()
        .map(|item| to_direct_charge_item(item))
        .collect();
    let outcome =
        direct_charge_tenant_groups_in_tx(&mut tx, &charge_items, ctx.dedup_retention_days).await?;
    let fallback_by_event: HashMap<Uuid, (Option<Uuid>, String)> = outcome
        .fallbacks
        .into_iter()
        .map(|fb| {
            (
                fb.item.event_id,
                (fb.reason.account_id(), fb.reason.error_message()),
            )
        })
        .collect();
    let rejected_by_event: HashMap<Uuid, String> = outcome
        .rejected
        .into_iter()
        .map(|rej| (rej.item.event_id, rej.formatted_error()))
        .collect();

    let mut done_ids = Vec::with_capacity(fenced_items.len());
    let mut done_seqs = Vec::with_capacity(fenced_items.len());
    let mut rejected_ids = Vec::new();
    let mut rejected_seqs = Vec::new();
    let mut rejected_msgs = Vec::new();
    let mut failed_items = Vec::new();
    for item in fenced_items {
        if let Some(err_msg) = rejected_by_event.get(&item.event_id) {
            rejected_ids.push(item.id);
            rejected_seqs.push(item.lease_seq);
            rejected_msgs.push(err_msg.as_str());
        } else if let Some((account_id, err_msg)) = fallback_by_event.get(&item.event_id) {
            failed_items.push((item.clone(), *account_id, err_msg.clone()));
        } else {
            done_ids.push(item.id);
            done_seqs.push(item.lease_seq);
        }
    }

    if !rejected_ids.is_empty() {
        sqlx::query(MARK_OUTBOX_REJECTED_DEAD_LETTER_SQL)
            .bind(&rejected_ids)
            .bind(&rejected_seqs)
            .bind(&rejected_msgs)
            .execute(&mut *tx)
            .await?;
    }
    if !done_ids.is_empty() {
        sqlx::query(MARK_OUTBOX_PROCESSED_SQL)
            .bind(&done_ids)
            .bind(&done_seqs)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    if !outcome.receipts.is_empty()
        && let Some(ref publisher) = ctx.charge_publisher
    {
        publisher
            .sample_lsn_and_enqueue(&ctx.db, outcome.receipts)
            .await;
    }

    let newly_charged = outcome
        .processed
        .into_iter()
        .filter(|p| p.newly_charged)
        .map(|p| (p.event_id, p.fallback_enqueued_at))
        .collect();
    Ok(OutboxTxResult {
        processed_count: done_ids.len(),
        newly_charged,
        failed_items,
    })
}

async fn process_batch_items(
    ctx: &OutboxLoopContext,
    items: Vec<UsageOutboxItem>,
) -> Result<(usize, usize), BillingError> {
    let mut ready = Vec::with_capacity(items.len());
    let mut fail_count = 0usize;

    for item in items {
        if item.billable_amount < Decimal::ZERO {
            fail_count += 1;
            let err = format!(
                "Outbox billable_amount must be non-negative, got {}",
                item.billable_amount
            );
            warn!(item_id = item.id, lease_seq = item.lease_seq, error = %err, "UsageOutbox item failed");
            mark_failed(&ctx.db, &item, item.account_id, &err, &ctx.config).await?;
            continue;
        }
        if item.saved_upstream_cost < Decimal::ZERO {
            fail_count += 1;
            let err = format!(
                "Outbox saved_upstream_cost must be non-negative, got {}",
                item.saved_upstream_cost
            );
            warn!(item_id = item.id, lease_seq = item.lease_seq, error = %err, "UsageOutbox item failed");
            mark_failed(&ctx.db, &item, item.account_id, &err, &ctx.config).await?;
            continue;
        }
        ready.push(item);
    }

    if ready.is_empty() {
        return Ok((0, fail_count));
    }

    match run_outbox_direct_charge_tx(ctx, &ready).await {
        Ok(tx_out) => {
            for (event_id, fallback_ts) in tx_out.newly_charged {
                record_charge_lag_for_event(event_id, fallback_ts);
            }
            for (item, resolved_account_id, err_msg) in tx_out.failed_items {
                fail_count += 1;
                warn!(
                    item_id = item.id,
                    event_id = %item.event_id,
                    lease_seq = item.lease_seq,
                    error = %err_msg,
                    "UsageOutbox direct charge deferred for retry"
                );
                mark_failed(
                    &ctx.db,
                    &item,
                    resolved_account_id.or(item.account_id),
                    &err_msg,
                    &ctx.config,
                )
                .await?;
            }
            Ok((tx_out.processed_count, fail_count))
        }
        Err(error) => {
            warn!(batch = ready.len(), error = %error, "UsageOutbox batch transaction failed; marking items failed");
            let err_str = error.to_string();
            for item in &ready {
                fail_count += 1;
                mark_failed(&ctx.db, item, item.account_id, &err_str, &ctx.config).await?;
            }
            Ok((0, fail_count))
        }
    }
}

async fn mark_failed(
    db: &PgPool,
    item: &UsageOutboxItem,
    resolved_account_id: Option<Uuid>,
    error: &str,
    config: &QueueConfig,
) -> Result<(), BillingError> {
    let mut tx = db.begin().await?;
    let retry_count: Option<i32> = sqlx::query_scalar(MARK_OUTBOX_FAILED_LOCK_SQL)
        .bind(item.id)
        .bind(item.lease_seq)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(retry_count) = retry_count else {
        tx.commit().await?;
        debug!(
            id = item.id,
            lease_seq = item.lease_seq,
            "mark_failed fenced out: usage_outbox row no longer owned by lease"
        );
        return Ok(());
    };
    let next_retry = retry_count + 1;
    if next_retry >= config.max_retries {
        let updated = sqlx::query(MARK_OUTBOX_DEAD_LETTER_SQL)
            .bind(item.id)
            .bind(error)
            .bind(item.lease_seq)
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() > 0 {
            sqlx::query(
                r"INSERT INTO charge_failures
                   (queue_id, tenant_id, account_id, amount, error_message, attempt_number)
                   VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(item.event_id)
            .bind(item.tenant_id)
            .bind(resolved_account_id.unwrap_or_else(Uuid::nil))
            .bind(item.billable_amount)
            .bind(error)
            .bind(next_retry)
            .execute(&mut *tx)
            .await?;
        }
    } else {
        let backoff_factor = 2i64.pow(u32::saturating_from(retry_count.clamp(0, 30)));
        let delay_secs = (config.retry_interval_secs * backoff_factor).min(3600);
        let next_attempt_at = Utc::now() + ChronoDuration::seconds(delay_secs);
        sqlx::query(MARK_OUTBOX_RETRY_SQL)
            .bind(item.id)
            .bind(next_attempt_at)
            .bind(error)
            .bind(item.lease_seq)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

impl Clone for UsageOutboxWorker {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            config: self.config.clone(),
            dedup_retention_days: self.dedup_retention_days,
            charge_publisher: self.charge_publisher.clone(),
            running: self.running.clone(),
            task_state: self.task_state.clone(),
        }
    }
}

#[cfg(test)]
mod outbox_sql_tests {
    use super::{
        CLAIM_PENDING_OUTBOX_SQL, MARK_OUTBOX_DEAD_LETTER_SQL, MARK_OUTBOX_FAILED_LOCK_SQL,
        MARK_OUTBOX_REJECTED_DEAD_LETTER_SQL, MARK_OUTBOX_RETRY_SQL,
    };

    #[test]
    fn outbox_sql_enforces_monotonic_lease_seq_fence() {
        assert!(CLAIM_PENDING_OUTBOX_SQL.contains("lease_seq = o.lease_seq + 1"));
        assert!(CLAIM_PENDING_OUTBOX_SQL.contains("o.lease_seq"));
        assert!(
            MARK_OUTBOX_FAILED_LOCK_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $2")
        );
        assert!(
            MARK_OUTBOX_DEAD_LETTER_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $3")
        );
        assert!(
            MARK_OUTBOX_REJECTED_DEAD_LETTER_SQL
                .contains("WHERE o.id = u.id AND o.status = 'processing' AND o.lease_seq = u.seq")
        );
        assert!(MARK_OUTBOX_REJECTED_DEAD_LETTER_SQL.contains("SET status = 'dead_letter'"));
        assert!(
            MARK_OUTBOX_RETRY_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $4")
        );
    }
}
