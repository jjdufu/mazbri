use crate::error::BillingError;
use crate::queue::ChargeQueue;
use crate::service::BillingService;
use crate::types::{QueueConfig, RecordUsageOutcome};
use chrono::{Duration as ChronoDuration, Utc};
use futures::stream::{self, StreamExt};
use mazbri_core::num::SaturatingFrom;
use rust_decimal::Decimal;
use sqlx::PgPool;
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
    o.lease_seq
";

/// Marks one outbox row processed with monotonic `lease_seq` fencing; runs in the same
/// transaction as `usage_records` upsert and `usage_charge_queue` enqueue.
const MARK_OUTBOX_PROCESSED_SQL: &str = "UPDATE usage_outbox SET status = 'processed', \
     processed_at = NOW(), error_message = NULL \
     WHERE id = $1 AND status = 'processing' AND lease_seq = $2";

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
    lease_seq: i64,
}

pub struct UsageOutboxWorker {
    db: PgPool,
    charge_queue: ChargeQueue,
    billing_service: Arc<BillingService>,
    config: QueueConfig,
    running: Arc<AtomicBool>,
    task_state: Arc<Mutex<TaskState>>,
}

impl UsageOutboxWorker {
    #[must_use]
    pub fn with_config(
        db: PgPool,
        billing_service: Arc<BillingService>,
        charge_queue: ChargeQueue,
        config: QueueConfig,
    ) -> Self {
        Self {
            db,
            charge_queue,
            billing_service,
            config: config.sanitized(),
            running: Arc::new(AtomicBool::new(false)),
            task_state: Arc::new(Mutex::new(TaskState::new())),
        }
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
            "UsageOutboxWorker starting (continuous drain)"
        );

        let mut handles = Vec::with_capacity(loops);
        for loop_id in 0..loops {
            let db = self.db.clone();
            let charge_queue = self.charge_queue.clone();
            let billing_service = self.billing_service.clone();
            let config = self.config.clone();
            let running = self.running.clone();
            let mut shutdown_rx = shutdown_tx.subscribe();
            handles.push(tokio::spawn(async move {
                run_outbox_loop(
                    loop_id,
                    db,
                    billing_service,
                    charge_queue,
                    config,
                    running,
                    &mut shutdown_rx,
                )
                .await;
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

async fn run_outbox_loop(
    loop_id: usize,
    db: PgPool,
    billing_service: Arc<BillingService>,
    charge_queue: ChargeQueue,
    config: QueueConfig,
    running: Arc<AtomicBool>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let idle = Duration::from_millis(config.idle_poll_ms);
    let mut reclaim_ticker = Instant::now()
        .checked_sub(Duration::from_secs(config.stale_processing_secs))
        .unwrap_or_else(Instant::now);

    loop {
        if !running.load(Ordering::Relaxed) || *shutdown_rx.borrow() {
            break;
        }

        if reclaim_ticker.elapsed() >= Duration::from_secs(config.stale_processing_secs) {
            if let Err(error) = reclaim_stale_outbox(&db, config.stale_processing_secs).await {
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
            result = process_batch(
                &db,
                &billing_service,
                &charge_queue,
                &config,
            ) => result,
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

async fn process_batch(
    db: &PgPool,
    billing_service: &Arc<BillingService>,
    charge_queue: &ChargeQueue,
    config: &QueueConfig,
) -> Result<usize, BillingError> {
    let items = fetch_pending(db, config.batch_size).await?;
    if items.is_empty() {
        return Ok(0);
    }
    let batch_len = items.len();
    let started = Instant::now();
    let _ = (config.max_concurrency, charge_queue);
    let batch_span = tracing::info_span!(parent: None, "billing.outbox_batch", batch = batch_len);
    mazbri_core::trace_spans::add_links(
        &batch_span,
        items.iter().filter_map(|item| item.trace_parent.as_deref()),
    );
    let linked_trace_ids = mazbri_core::trace_spans::linked_trace_ids(
        items.iter().filter_map(|item| item.trace_parent.as_deref()),
    );
    let (ok_count, fail_count) = process_batch_items(db, billing_service, items, config)
        .instrument(batch_span)
        .await?;
    info!(
        batch = batch_len,
        success = ok_count,
        failed = fail_count,
        elapsed_ms = u64::saturating_from(started.elapsed().as_millis()),
        linked_trace_ids,
        "usage_outbox batch done"
    );
    Ok(batch_len)
}

async fn fetch_pending(db: &PgPool, limit: i32) -> Result<Vec<UsageOutboxItem>, BillingError> {
    let rows = sqlx::query_as::<_, UsageOutboxItem>(CLAIM_PENDING_OUTBOX_SQL)
        .bind(i64::from(limit))
        .fetch_all(db)
        .await?;
    Ok(rows)
}

async fn process_batch_items(
    db: &PgPool,
    billing_service: &Arc<BillingService>,
    items: Vec<UsageOutboxItem>,
    config: &QueueConfig,
) -> Result<(usize, usize), BillingError> {
    use std::collections::{HashMap, HashSet};

    let mut ready: Vec<(UsageOutboxItem, Uuid)> = Vec::with_capacity(items.len());
    let mut fail_count = 0usize;

    for item in items {
        if item.billable_amount < Decimal::ZERO {
            fail_count += 1;
            let err = format!(
                "Outbox billable_amount must be non-negative, got {}",
                item.billable_amount
            );
            warn!(item_id = item.id, lease_seq = item.lease_seq, error = %err, "UsageOutbox item failed");
            mark_failed(db, item.id, item.lease_seq, &err, config).await?;
            continue;
        }
        let account_res = match item.account_id {
            Some(account_id) => Ok(account_id),
            None => billing_service
                .try_get_account_id(item.tenant_id)
                .await
                .and_then(|opt| opt.ok_or(BillingError::AccountNotFound(item.tenant_id))),
        };
        match account_res {
            Ok(account_id) => ready.push((item, account_id)),
            Err(error) => {
                fail_count += 1;
                warn!(item_id = item.id, lease_seq = item.lease_seq, error = %error, "UsageOutbox item failed");
                mark_failed(db, item.id, item.lease_seq, &error.to_string(), config).await?;
            }
        }
    }

    if ready.is_empty() {
        return Ok((0, fail_count));
    }

    let tx_res: Result<usize, BillingError> = async {
        let mut tx = db.begin().await?;

        // Step 1: Batch lease-fence usage_outbox rows inside the transaction.
        let outbox_ids: Vec<i64> = ready.iter().map(|(i, _)| i.id).collect();
        let lease_seqs: Vec<i64> = ready.iter().map(|(i, _)| i.lease_seq).collect();
        let fenced_ids: Vec<i64> = sqlx::query_scalar(
            r"UPDATE usage_outbox o
              SET status = 'processed', processed_at = NOW(), error_message = NULL
              FROM UNNEST($1::bigint[], $2::bigint[]) AS u(id, seq)
              WHERE o.id = u.id AND o.status = 'processing' AND o.lease_seq = u.seq
              RETURNING o.id",
        )
        .bind(&outbox_ids)
        .bind(&lease_seqs)
        .fetch_all(&mut *tx)
        .await?;

        let fenced_set: HashSet<i64> = fenced_ids.into_iter().collect();
        let fenced_items: Vec<&(UsageOutboxItem, Uuid)> = ready
            .iter()
            .filter(|(i, _)| fenced_set.contains(&i.id))
            .collect();
        if fenced_items.is_empty() {
            tx.commit().await?;
            return Ok(ready.len());
        }

        // Step 2: Pre-generate charge_queue_id and batch-insert usage_records in one UNNEST.
        let n = fenced_items.len();
        let mut tenant_ids = Vec::with_capacity(n);
        let mut account_ids = Vec::with_capacity(n);
        let mut api_endpoints = Vec::with_capacity(n);
        let mut http_methods = Vec::with_capacity(n);
        let mut response_statuses = Vec::with_capacity(n);
        let mut request_sizes = Vec::with_capacity(n);
        let mut response_sizes = Vec::with_capacity(n);
        let mut durations = Vec::with_capacity(n);
        let mut unit_prices = Vec::with_capacity(n);
        let mut billable_amounts = Vec::with_capacity(n);
        let mut billable_units = Vec::with_capacity(n);
        let mut product_ids = Vec::with_capacity(n);
        let mut billing_codes = Vec::with_capacity(n);
        let mut event_ids = Vec::with_capacity(n);
        let mut request_ids = Vec::with_capacity(n);
        let mut charge_statuses: Vec<&'static str> = Vec::with_capacity(n);
        let mut charge_queue_ids: Vec<Option<Uuid>> = Vec::with_capacity(n);

        for (item, account_id) in &fenced_items {
            let need_charge = item.billable_amount > Decimal::ZERO;
            let qid = need_charge.then(Uuid::now_v7);
            tenant_ids.push(item.tenant_id);
            account_ids.push(*account_id);
            api_endpoints.push(item.api_endpoint.as_str());
            http_methods.push(item.http_method.as_str());
            response_statuses.push(item.response_status);
            request_sizes.push(item.request_size);
            response_sizes.push(item.response_size);
            durations.push(item.billing_service_duration_ms);
            unit_prices.push(item.unit_price);
            billable_amounts.push(item.billable_amount);
            billable_units.push(item.billable_units.max(0));
            product_ids.push(item.product_id.as_deref());
            billing_codes.push(item.billing_code);
            event_ids.push(item.event_id);
            request_ids.push(item.request_id.as_str());
            charge_statuses.push(if need_charge { "queued" } else { "pending" });
            charge_queue_ids.push(qid);
        }

        let inserted_rows: Vec<(i64, Uuid, Option<Uuid>)> = sqlx::query_as(
            r"INSERT INTO usage_records (
                tenant_id, account_id, api_endpoint, http_method, response_status,
                request_size, response_size, billing_service_duration_ms,
                unit_price, billable_amount, billable_units,
                product_id, billing_code, event_id, request_id,
                charge_status, charge_queue_id
            )
            SELECT * FROM UNNEST(
                $1::uuid[], $2::uuid[], $3::varchar[], $4::varchar[], $5::int4[],
                $6::bigint[], $7::bigint[], $8::int4[],
                $9::numeric[], $10::numeric[], $11::bigint[],
                $12::varchar[], $13::int2[], $14::uuid[], $15::varchar[],
                $16::varchar[], $17::uuid[]
            )
            ON CONFLICT (event_id) WHERE event_id IS NOT NULL DO NOTHING
            RETURNING id, event_id, charge_queue_id",
        )
        .bind(&tenant_ids)
        .bind(&account_ids)
        .bind(&api_endpoints)
        .bind(&http_methods)
        .bind(&response_statuses)
        .bind(&request_sizes)
        .bind(&response_sizes)
        .bind(&durations)
        .bind(&unit_prices)
        .bind(&billable_amounts)
        .bind(&billable_units)
        .bind(&product_ids)
        .bind(&billing_codes)
        .bind(&event_ids)
        .bind(&request_ids)
        .bind(&charge_statuses)
        .bind(&charge_queue_ids)
        .fetch_all(&mut *tx)
        .await?;

        let mut inserted_map: HashMap<Uuid, (i64, Option<Uuid>)> =
            HashMap::with_capacity(inserted_rows.len());
        for (rid, ev_id, qid) in inserted_rows {
            inserted_map.insert(ev_id, (rid, qid));
        }

        // Step 3: Batch-insert usage_charge_queue rows for newly inserted billable records.
        let mut q_ids = Vec::new();
        let mut q_tenants = Vec::new();
        let mut q_accounts = Vec::new();
        let mut q_rids = Vec::new();
        let mut q_amounts = Vec::new();
        let mut q_traces: Vec<Option<&str>> = Vec::new();

        for (item, account_id) in &fenced_items {
            if item.billable_amount <= Decimal::ZERO {
                continue;
            }
            if let Some(&(rid, Some(qid))) = inserted_map.get(&item.event_id) {
                q_ids.push(qid);
                q_tenants.push(item.tenant_id);
                q_accounts.push(*account_id);
                q_rids.push(rid);
                q_amounts.push(item.billable_amount);
                q_traces.push(item.trace_parent.as_deref());
            }
        }

        if !q_ids.is_empty() {
            sqlx::query(
                r"INSERT INTO usage_charge_queue (
                    id, tenant_id, account_id, usage_record_id, amount,
                    status, trace_parent
                )
                SELECT u.id, u.tenant_id, u.account_id, u.usage_record_id, u.amount,
                       'pending', u.trace_parent
                FROM UNNEST(
                    $1::uuid[], $2::uuid[], $3::uuid[], $4::bigint[], $5::numeric[], $6::varchar[]
                ) AS u(id, tenant_id, account_id, usage_record_id, amount, trace_parent)
                ON CONFLICT (usage_record_id) DO NOTHING",
            )
            .bind(&q_ids)
            .bind(&q_tenants)
            .bind(&q_accounts)
            .bind(&q_rids)
            .bind(&q_amounts)
            .bind(&q_traces)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(ready.len())
    }
    .await;

    match tx_res {
        Ok(ok_count) => Ok((ok_count, fail_count)),
        Err(error) => {
            warn!(batch = ready.len(), error = %error, "UsageOutbox batch transaction failed; marking items failed");
            let err_str = error.to_string();
            for (item, _) in &ready {
                fail_count += 1;
                mark_failed(db, item.id, item.lease_seq, &err_str, config).await?;
            }
            Ok((0, fail_count))
        }
    }
}

async fn mark_failed(
    db: &PgPool,
    id: i64,
    lease_seq: i64,
    error: &str,
    config: &QueueConfig,
) -> Result<(), BillingError> {
    let mut tx = db.begin().await?;
    let retry_count: Option<i32> = sqlx::query_scalar(MARK_OUTBOX_FAILED_LOCK_SQL)
        .bind(id)
        .bind(lease_seq)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(retry_count) = retry_count else {
        tx.commit().await?;
        debug!(
            id,
            lease_seq, "mark_failed fenced out: usage_outbox row no longer owned by lease"
        );
        return Ok(());
    };
    let next_retry = retry_count + 1;
    if next_retry >= config.max_retries {
        sqlx::query(MARK_OUTBOX_DEAD_LETTER_SQL)
            .bind(id)
            .bind(error)
            .bind(lease_seq)
            .execute(&mut *tx)
            .await?;
    } else {
        let backoff_factor = 2i64.pow(u32::saturating_from(retry_count.clamp(0, 30)));
        let delay_secs = (config.retry_interval_secs * backoff_factor).min(3600);
        let next_attempt_at = Utc::now() + ChronoDuration::seconds(delay_secs);
        sqlx::query(MARK_OUTBOX_RETRY_SQL)
            .bind(id)
            .bind(next_attempt_at)
            .bind(error)
            .bind(lease_seq)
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
            charge_queue: self.charge_queue.clone(),
            billing_service: self.billing_service.clone(),
            config: self.config.clone(),
            running: self.running.clone(),
            task_state: self.task_state.clone(),
        }
    }
}

#[cfg(test)]
mod outbox_sql_tests {
    use super::{
        CLAIM_PENDING_OUTBOX_SQL, MARK_OUTBOX_DEAD_LETTER_SQL, MARK_OUTBOX_FAILED_LOCK_SQL,
        MARK_OUTBOX_PROCESSED_SQL, MARK_OUTBOX_RETRY_SQL,
    };

    #[test]
    fn outbox_sql_enforces_monotonic_lease_seq_fence() {
        assert!(CLAIM_PENDING_OUTBOX_SQL.contains("lease_seq = o.lease_seq + 1"));
        assert!(CLAIM_PENDING_OUTBOX_SQL.contains("o.lease_seq"));
        assert!(MARK_OUTBOX_PROCESSED_SQL.contains("status = 'processed'"));
        assert!(
            MARK_OUTBOX_PROCESSED_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $2")
        );
        assert!(
            MARK_OUTBOX_FAILED_LOCK_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $2")
        );
        assert!(
            MARK_OUTBOX_DEAD_LETTER_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $3")
        );
        assert!(
            MARK_OUTBOX_RETRY_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $4")
        );
    }
}
