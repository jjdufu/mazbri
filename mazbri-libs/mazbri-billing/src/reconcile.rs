//! L3 billing reconciliation: gateway access log (`ClickHouse`) vs `usage_records`.
//!
//! For a closed window `[start, end)` (end <= now - `close_lag_secs`), processed in
//! `chunk_secs` slices:
//! * forward:
//!   1. Phase 1 streams only `event_id` (`FORMAT TabSeparated`) for `billable = 1` rows,
//!      deduplicates into `forward_ids`, sorts UUIDs (`UUIDv7` lexicographical = chronological),
//!      and queries `usage_records` and `usage_outbox` in `pg_batch_size` batches.
//!      - `status = 'dead_letter'` records `outbox_dead_letter` anomaly directly;
//!      - `pending` / `processing` / `failed` are skipped as in-flight;
//!      - `processed` without `usage_records` records `outbox_orphan_processed` and resets to `pending`.
//!   2. Phase 2 only queries full 12 columns (`FORMAT JSONEachRow` with `FINAL` and `[s, e)`) for
//!      genuinely absent `MissingReenqueue` events, rebuilds `UsageOutboxEvent`, and inserts into
//!      `usage_outbox` with `ON CONFLICT (event_id) DO NOTHING`.
//! * reverse: `usage_records` created in the slice are checked against a 3-slice sliding window
//!   `[prev, curr, next]` of `forward_ids` in memory first; only unmatched IDs trigger targeted
//!   `±skew_secs` and 72h `IN (...)` checks against `ClickHouse` before recording
//!   `missing_in_access_log` anomalies.

use crate::calculator::CalculationResult;
use crate::service::UsageOutboxEvent;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{error, info, warn};
use uuid::Uuid;

const RECLAIM_STALE_RUNNING_SQL: &str = "UPDATE billing_reconcile_runs \
     SET status = 'requested', started_at = NULL, \
         error = COALESCE(error, 'reclaimed stale running (>15m)') \
     WHERE status = 'running' \
       AND started_at < NOW() - INTERVAL '15 minutes'";

const CLAIM_RUN_SQL: &str = "UPDATE billing_reconcile_runs SET status='running', started_at=NOW() \
     WHERE id = (SELECT id FROM billing_reconcile_runs WHERE status='requested' \
                 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) \
     RETURNING id, window_start, window_end, started_at";

const MARK_RUN_DONE_SQL: &str = "UPDATE billing_reconcile_runs \
     SET status='done', billable_count=$2, missing_count=$3, \
         reenqueued_count=$4, reverse_count=$5, finished_at=NOW() \
     WHERE id=$1 AND status='running' AND started_at=$6";

const MARK_RUN_FAILED_SQL: &str = "UPDATE billing_reconcile_runs \
     SET status='failed', error=$2, finished_at=NOW() \
     WHERE id=$1 AND status='running' AND started_at=$3";

const RELEASE_RUN_INTERRUPTED_SQL: &str = "UPDATE billing_reconcile_runs \
     SET status = 'requested', started_at = NULL \
     WHERE id = $1 AND status = 'running' AND started_at = $2";

const ALLOWED_CH_TABLE_NAME: &str = "request_logs";
const FORBIDDEN_CH_SCHEMAS: &[&str] = &["system", "information_schema", "INFORMATION_SCHEMA"];

const MAX_CH_LINE_BYTES: usize = 4096;
const YIELD_EVERY_LINES: usize = 4096;
const MIN_CHUNK_SECS: i64 = 10;
const MAX_CHUNK_PAUSE_MS: u64 = 1000;
const MIN_PG_BATCH_SIZE: usize = 100;
const MAX_PG_BATCH_SIZE: usize = 20_000;

/// Validate that `table` is a safe `ClickHouse` identifier targeting the whitelisted
/// `request_logs` table (`request_logs` or `<schema>.request_logs`).
///
/// # Errors
///
/// Returns an error string when `table` is empty, contains non-identifier characters,
/// targets a forbidden schema, or does not reference `request_logs`.
pub fn validate_clickhouse_table_ident(table: &str) -> Result<&str, String> {
    let valid_ident = |seg: &str| -> bool {
        !seg.is_empty()
            && seg.len() <= 64
            && seg
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };

    if table.is_empty() || table.len() > 128 || table.trim() != table {
        return Err("clickhouse_table must be a non-empty identifier without whitespace".into());
    }
    let parts: Vec<&str> = table.split('.').collect();
    match parts.as_slice() {
        [tbl] => {
            if !valid_ident(tbl) || *tbl != ALLOWED_CH_TABLE_NAME {
                return Err(format!(
                    "clickhouse_table '{table}' is not in identifier whitelist ({ALLOWED_CH_TABLE_NAME})"
                ));
            }
        }
        [schema, tbl] => {
            if !valid_ident(schema)
                || FORBIDDEN_CH_SCHEMAS
                    .iter()
                    .any(|s| schema.eq_ignore_ascii_case(s))
                || !valid_ident(tbl)
                || *tbl != ALLOWED_CH_TABLE_NAME
            {
                return Err(format!(
                    "clickhouse_table '{table}' is not in identifier whitelist (<schema>.{ALLOWED_CH_TABLE_NAME})"
                ));
            }
        }
        _ => {
            return Err(format!(
                "clickhouse_table '{table}' must be '{ALLOWED_CH_TABLE_NAME}' or '<schema>.{ALLOWED_CH_TABLE_NAME}'"
            ));
        }
    }
    Ok(table)
}

const SCHEDULE_WATERMARK_SQL: &str = "SELECT max(window_end) FROM billing_reconcile_runs \
     WHERE trigger = 'schedule' AND status = 'done'";

const SCHEDULE_UPSERT_SQL: &str = "INSERT INTO billing_reconcile_runs (window_start, window_end, trigger, status) \
     VALUES ($1, $2, 'schedule', 'requested') \
     ON CONFLICT (window_start, window_end) WHERE trigger = 'schedule' \
     DO UPDATE SET status = 'requested', error = NULL \
     WHERE billing_reconcile_runs.status = 'failed' \
       AND billing_reconcile_runs.finished_at < NOW() - INTERVAL '5 minutes'";

const FORWARD_USAGE_PRUNED_SQL: &str = "SELECT event_id FROM usage_records \
     WHERE recorded_at >= $2 AND recorded_at <= $3 AND event_id = ANY($1)";

const FORWARD_OUTBOX_STATUS_SQL: &str =
    "SELECT event_id, status::text, tenant_id FROM usage_outbox WHERE event_id = ANY($1)";

const RESET_ORPHAN_PROCESSED_OUTBOX_SQL: &str = "UPDATE usage_outbox \
     SET status = 'pending', next_attempt_at = NOW(), processed_at = NULL, \
         error_message = 'reconcile: reset orphan processed row', updated_at = NOW() \
     WHERE event_id = $1 AND status = 'processed' \
       AND NOT EXISTS (SELECT 1 FROM usage_records WHERE event_id = $1 AND recorded_at = $2)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardDisposition {
    AlreadyRecorded,
    OutboxDeadLetter,
    OutboxInFlight,
    OutboxOrphanProcessed,
    MissingReenqueue,
}

fn classify_forward_event(
    in_usage_records: bool,
    outbox_status: Option<&str>,
) -> ForwardDisposition {
    if in_usage_records {
        return ForwardDisposition::AlreadyRecorded;
    }
    match outbox_status {
        Some("dead_letter") => ForwardDisposition::OutboxDeadLetter,
        Some("pending" | "processing" | "failed") => ForwardDisposition::OutboxInFlight,
        Some("processed") => ForwardDisposition::OutboxOrphanProcessed,
        _ => ForwardDisposition::MissingReenqueue,
    }
}

/// `[reconcile]` in the billing config.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReconcileConfig {
    pub enabled: bool,
    /// Scheduled window length and cadence.
    pub window_secs: i64,
    /// A window is only reconciled once `now - close_lag_secs >= window_end`.
    pub close_lag_secs: i64,
    pub chunk_secs: i64,
    pub skew_secs: i64,
    /// How often the job looks for requested runs / due windows.
    pub poll_secs: u64,
    /// Smooth pause in milliseconds after each completed slice (0 = no pause).
    pub chunk_pause_ms: u64,
    /// Batch size for `PostgreSQL` `ANY($1)` array queries.
    pub pg_batch_size: usize,
    pub clickhouse_url: String,
    pub clickhouse_user: String,
    pub clickhouse_password: String,
    pub clickhouse_table: String,
}

impl ReconcileConfig {
    /// Validate reconcile configuration bounds and `ClickHouse` table identifier.
    ///
    /// # Errors
    ///
    /// Returns an error string when any parameter is outside its safe operating range.
    pub fn validate(&self) -> Result<(), String> {
        validate_clickhouse_table_ident(&self.clickhouse_table)?;
        if self.chunk_secs < MIN_CHUNK_SECS {
            return Err(format!(
                "reconcile.chunk_secs must be >= {MIN_CHUNK_SECS} (got {})",
                self.chunk_secs
            ));
        }
        if self.chunk_pause_ms > MAX_CHUNK_PAUSE_MS {
            return Err(format!(
                "reconcile.chunk_pause_ms must be <= {MAX_CHUNK_PAUSE_MS} (got {})",
                self.chunk_pause_ms
            ));
        }
        if !(MIN_PG_BATCH_SIZE..=MAX_PG_BATCH_SIZE).contains(&self.pg_batch_size) {
            return Err(format!(
                "reconcile.pg_batch_size must be in {MIN_PG_BATCH_SIZE}..={MAX_PG_BATCH_SIZE} (got {})",
                self.pg_batch_size
            ));
        }
        Ok(())
    }
}

impl std::fmt::Debug for ReconcileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReconcileConfig")
            .field("enabled", &self.enabled)
            .field("window_secs", &self.window_secs)
            .field("close_lag_secs", &self.close_lag_secs)
            .field("chunk_secs", &self.chunk_secs)
            .field("skew_secs", &self.skew_secs)
            .field("poll_secs", &self.poll_secs)
            .field("chunk_pause_ms", &self.chunk_pause_ms)
            .field("pg_batch_size", &self.pg_batch_size)
            .field("clickhouse_url", &self.clickhouse_url)
            .field("clickhouse_user", &self.clickhouse_user)
            .field(
                "clickhouse_password",
                if self.clickhouse_password.is_empty() {
                    &""
                } else {
                    &"<REDACTED>"
                },
            )
            .field("clickhouse_table", &self.clickhouse_table)
            .finish()
    }
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_secs: 3600,
            close_lag_secs: 600,
            chunk_secs: 60,
            skew_secs: 300,
            poll_secs: 5,
            chunk_pause_ms: 50,
            pg_batch_size: 5000,
            clickhouse_url: String::new(),
            clickhouse_user: "default".into(),
            clickhouse_password: String::new(),
            clickhouse_table: "mazbri_logs.request_logs".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct AccessRow {
    event_id: String,
    request_id: String,
    tenant_id: String,
    product_id: String,
    method: String,
    path: String,
    status_code: u16,
    request_bytes: u64,
    response_bytes: u64,
    duration_ms: u64,
    price: String,
    billing_code: i16,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct RunStats {
    billable: i64,
    missing: i64,
    reenqueued: i64,
    dead_letter: i64,
    reverse: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum RunOutcome {
    Completed(RunStats),
    Interrupted,
}

struct ReverseWindow<'a> {
    prev: Option<&'a HashSet<Uuid>>,
    curr: &'a HashSet<Uuid>,
    next: &'a HashSet<Uuid>,
}

type ClaimedRun = (i64, DateTime<Utc>, DateTime<Utc>, DateTime<Utc>);

#[async_trait]
trait ReconcileStore: Send + Sync {
    async fn reclaim_stale_running(&self) -> Result<u64, String>;
    async fn schedule_watermark(&self) -> Result<Option<DateTime<Utc>>, String>;
    async fn schedule_upsert(&self, start: DateTime<Utc>, end: DateTime<Utc>)
    -> Result<(), String>;
    async fn claim_run(&self) -> Result<Option<ClaimedRun>, String>;
    async fn mark_run_done(
        &self,
        id: i64,
        stats: &RunStats,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String>;
    async fn mark_run_failed(
        &self,
        id: i64,
        err: &str,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String>;
    async fn release_run_interrupted(
        &self,
        id: i64,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String>;
    async fn find_usage_records_in_range(
        &self,
        ids: &[Uuid],
        min_ts: DateTime<Utc>,
        max_ts: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, String>;
    async fn find_outbox_statuses(&self, ids: &[Uuid])
    -> Result<Vec<(Uuid, String, Uuid)>, String>;
    async fn record_anomaly(
        &self,
        run_id: i64,
        kind: &str,
        event_id: Uuid,
        usage_record_id: Option<i64>,
    ) -> Result<(), String>;
    async fn reset_orphan_processed_outbox(
        &self,
        event_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<u64, String>;
    async fn enqueue_outbox_event(&self, event: &UsageOutboxEvent) -> Result<u64, String>;
    async fn list_usage_records_in_slice(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(i64, Uuid)>, String>;
}

struct PgReconcileStore {
    db: PgPool,
}

#[async_trait]
impl ReconcileStore for PgReconcileStore {
    async fn reclaim_stale_running(&self) -> Result<u64, String> {
        sqlx::query(RECLAIM_STALE_RUNNING_SQL)
            .execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn schedule_watermark(&self) -> Result<Option<DateTime<Utc>>, String> {
        sqlx::query_scalar(SCHEDULE_WATERMARK_SQL)
            .fetch_one(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn schedule_upsert(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(), String> {
        sqlx::query(SCHEDULE_UPSERT_SQL)
            .bind(start)
            .bind(end)
            .execute(&self.db)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn claim_run(&self) -> Result<Option<ClaimedRun>, String> {
        sqlx::query_as(CLAIM_RUN_SQL)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn mark_run_done(
        &self,
        id: i64,
        stats: &RunStats,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String> {
        sqlx::query(MARK_RUN_DONE_SQL)
            .bind(id)
            .bind(stats.billable)
            .bind(stats.missing)
            .bind(stats.reenqueued)
            .bind(stats.reverse)
            .bind(started_at)
            .execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn mark_run_failed(
        &self,
        id: i64,
        err: &str,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String> {
        sqlx::query(MARK_RUN_FAILED_SQL)
            .bind(id)
            .bind(err)
            .bind(started_at)
            .execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn release_run_interrupted(
        &self,
        id: i64,
        started_at: DateTime<Utc>,
    ) -> Result<u64, String> {
        sqlx::query(RELEASE_RUN_INTERRUPTED_SQL)
            .bind(id)
            .bind(started_at)
            .execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn find_usage_records_in_range(
        &self,
        ids: &[Uuid],
        min_ts: DateTime<Utc>,
        max_ts: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, String> {
        sqlx::query_scalar(FORWARD_USAGE_PRUNED_SQL)
            .bind(ids)
            .bind(min_ts)
            .bind(max_ts)
            .fetch_all(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn find_outbox_statuses(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, String, Uuid)>, String> {
        sqlx::query_as(FORWARD_OUTBOX_STATUS_SQL)
            .bind(ids)
            .fetch_all(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn record_anomaly(
        &self,
        run_id: i64,
        kind: &str,
        event_id: Uuid,
        usage_record_id: Option<i64>,
    ) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO billing_reconcile_anomalies (run_id, kind, event_id, usage_record_id) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (kind, event_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(kind)
        .bind(event_id)
        .bind(usage_record_id)
        .execute(&self.db)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    async fn reset_orphan_processed_outbox(
        &self,
        event_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<u64, String> {
        sqlx::query(RESET_ORPHAN_PROCESSED_OUTBOX_SQL)
            .bind(event_id)
            .bind(recorded_at)
            .execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn enqueue_outbox_event(&self, event: &UsageOutboxEvent) -> Result<u64, String> {
        let q =
            crate::repository::queries::outbox_insert_query(event).map_err(|e| e.to_string())?;
        q.execute(&self.db)
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| e.to_string())
    }

    async fn list_usage_records_in_slice(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<(i64, Uuid)>, String> {
        sqlx::query_as(
            "SELECT id, event_id FROM usage_records \
             WHERE recorded_at >= $1 AND recorded_at < $2 AND event_id IS NOT NULL",
        )
        .bind(start)
        .bind(end)
        .fetch_all(&self.db)
        .await
        .map_err(|e| e.to_string())
    }
}

struct EventIdStreamParser {
    buf: Vec<u8>,
    ids: HashSet<Uuid>,
    since_yield: usize,
}

impl EventIdStreamParser {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
            ids: HashSet::new(),
            since_yield: 0,
        }
    }

    fn parse_line(&mut self, bytes: &[u8]) -> Result<(), String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| format!("clickhouse stream invalid utf-8: {e}"))?;
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(());
        }
        let id = Uuid::parse_str(trimmed).map_err(|e| {
            let preview: String = trimmed.chars().take(120).collect();
            format!("clickhouse stream invalid event_id '{preview}': {e}")
        })?;
        self.ids.insert(id);
        self.since_yield += 1;
        Ok(())
    }

    async fn feed_chunk(&mut self, mut rest: &[u8]) -> Result<(), String> {
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            let piece = &rest[..pos];
            if self.buf.len().saturating_add(piece.len()) > MAX_CH_LINE_BYTES {
                return Err(format!(
                    "clickhouse stream line exceeds {MAX_CH_LINE_BYTES} bytes"
                ));
            }
            if self.buf.is_empty() {
                self.parse_line(piece)?;
            } else {
                self.buf.extend_from_slice(piece);
                let line = std::mem::take(&mut self.buf);
                let res = self.parse_line(&line);
                self.buf = line;
                self.buf.clear();
                res?;
            }
            rest = &rest[pos + 1..];
            if self.since_yield >= YIELD_EVERY_LINES {
                self.since_yield = 0;
                tokio::task::yield_now().await;
            }
        }
        if !rest.is_empty() {
            if self.buf.len().saturating_add(rest.len()) > MAX_CH_LINE_BYTES {
                return Err(format!(
                    "clickhouse stream line exceeds {MAX_CH_LINE_BYTES} bytes"
                ));
            }
            self.buf.extend_from_slice(rest);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<HashSet<Uuid>, String> {
        if !self.buf.is_empty() {
            let tail = std::mem::take(&mut self.buf);
            self.parse_line(&tail)?;
        }
        Ok(self.ids)
    }
}

pub struct ReconcileJob {
    cfg: ReconcileConfig,
    store: Arc<dyn ReconcileStore>,
    http: reqwest::Client,
}

/// Floor `t` to a multiple of `step` seconds.
#[must_use]
pub fn align_down(t: i64, step: i64) -> i64 {
    let step = step.max(1);
    t.div_euclid(step) * step
}

/// Next scheduled window after `last_end` (or the latest closed window), if closed at `now`.
#[must_use]
pub fn next_due_window(
    last_end: Option<i64>,
    now: i64,
    window: i64,
    lag: i64,
) -> Option<(i64, i64)> {
    let window = window.max(60);
    let closed_until = align_down(now - lag, window);
    let start = last_end.unwrap_or(closed_until - window);
    let end = start + window;
    (end <= closed_until).then_some((start, end))
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow_and_update() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow_and_update() {
            return;
        }
    }
}

async fn run_cancellable<T, F>(
    shutdown: &mut watch::Receiver<bool>,
    fut: F,
) -> Result<Option<T>, String>
where
    F: Future<Output = Result<T, String>>,
{
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => Ok(None),
        res = fut => res.map(Some),
    }
}

impl ReconcileJob {
    /// # Errors
    ///
    /// Fails fast during startup assembly if `cfg` is invalid or the `ClickHouse` HTTP client
    /// cannot be constructed.
    pub fn new(cfg: ReconcileConfig, db: PgPool) -> Result<Self, String> {
        Self::with_store(cfg, Arc::new(PgReconcileStore { db }))
    }

    fn with_store(cfg: ReconcileConfig, store: Arc<dyn ReconcileStore>) -> Result<Self, String> {
        cfg.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("failed to build reconcile HTTP client: {e}"))?;
        Ok(Self { cfg, store, http })
    }

    #[must_use]
    pub fn spawn(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!(
                window_secs = self.cfg.window_secs,
                close_lag_secs = self.cfg.close_lag_secs,
                chunk_secs = self.cfg.chunk_secs,
                chunk_pause_ms = self.cfg.chunk_pause_ms,
                pg_batch_size = self.cfg.pg_batch_size,
                "billing reconcile job started"
            );
            loop {
                if *shutdown.borrow_and_update() {
                    break;
                }
                if let Err(e) = self.tick(&mut shutdown).await {
                    warn!(error = %e, "reconcile tick failed");
                }
                if *shutdown.borrow_and_update() {
                    break;
                }
                tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown) => break,
                    () = tokio::time::sleep(Duration::from_secs(self.cfg.poll_secs.max(1))) => {}
                }
            }
        })
    }

    async fn tick(&self, shutdown: &mut watch::Receiver<bool>) -> Result<(), String> {
        self.cfg.validate()?;
        self.reclaim_stale_running().await?;
        self.schedule_due().await?;
        while !*shutdown.borrow_and_update() {
            let Some((id, start, end, started_at)) = self.claim().await? else {
                break;
            };
            info!(run_id = id, %start, %end, "reconcile run started");
            match self.run_window(id, start, end, shutdown).await {
                Ok(RunOutcome::Completed(s)) => {
                    let updated = self.store.mark_run_done(id, &s, started_at).await?;
                    info!(
                        run_id = id,
                        updated,
                        billable = s.billable,
                        missing = s.missing,
                        reenqueued = s.reenqueued,
                        dead_letter = s.dead_letter,
                        reverse = s.reverse,
                        "reconcile run done"
                    );
                }
                Ok(RunOutcome::Interrupted) => {
                    let released = self.store.release_run_interrupted(id, started_at).await?;
                    info!(
                        run_id = id,
                        released, "reconcile run interrupted by shutdown; released to requested"
                    );
                    break;
                }
                Err(e) => {
                    error!(run_id = id, error = %e, "reconcile run failed");
                    let _ = self.store.mark_run_failed(id, &e, started_at).await?;
                }
            }
        }
        Ok(())
    }

    async fn reclaim_stale_running(&self) -> Result<u64, String> {
        let reclaimed = self.store.reclaim_stale_running().await?;
        if reclaimed > 0 {
            warn!(
                reclaimed,
                "reclaimed stale billing_reconcile_runs stuck in running (>15m)"
            );
        }
        Ok(reclaimed)
    }

    async fn schedule_due(&self) -> Result<(), String> {
        let last = self.store.schedule_watermark().await?;
        let now = Utc::now().timestamp();
        if let Some((s, e)) = next_due_window(
            last.map(|t| t.timestamp()),
            now,
            self.cfg.window_secs,
            self.cfg.close_lag_secs,
        ) {
            self.store.schedule_upsert(ts(s), ts(e)).await?;
        }
        Ok(())
    }

    async fn claim(&self) -> Result<Option<ClaimedRun>, String> {
        self.store.claim_run().await
    }

    async fn run_window(
        &self,
        run_id: i64,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<RunOutcome, String> {
        let mut stats = RunStats::default();
        let chunk = ChronoDuration::seconds(self.cfg.chunk_secs.max(MIN_CHUNK_SECS));
        let mut s = start;
        let mut prev_ids: Option<HashSet<Uuid>> = None;
        let mut curr_ids_opt: Option<HashSet<Uuid>> = None;

        while s < end {
            if *shutdown.borrow_and_update() {
                return Ok(RunOutcome::Interrupted);
            }
            let e = (s + chunk).min(end);
            let curr_ids = if let Some(prefetched) = curr_ids_opt.take() {
                prefetched
            } else {
                let Some(ids) = run_cancellable(shutdown, self.fetch_forward_ids(s, e)).await?
                else {
                    return Ok(RunOutcome::Interrupted);
                };
                ids
            };

            if run_cancellable(
                shutdown,
                self.forward_with_ids(run_id, s, e, &curr_ids, &mut stats),
            )
            .await?
            .is_none()
            {
                return Ok(RunOutcome::Interrupted);
            }

            let next_end = if e < end {
                (e + chunk).min(end)
            } else {
                e + chunk
            };
            let Some(next_ids) =
                run_cancellable(shutdown, self.fetch_forward_ids(e, next_end)).await?
            else {
                return Ok(RunOutcome::Interrupted);
            };

            let reverse_window = ReverseWindow {
                prev: prev_ids.as_ref(),
                curr: &curr_ids,
                next: &next_ids,
            };
            if run_cancellable(
                shutdown,
                self.reverse(run_id, s, e, &reverse_window, &mut stats),
            )
            .await?
            .is_none()
            {
                return Ok(RunOutcome::Interrupted);
            }

            prev_ids = Some(curr_ids);
            if e < end {
                curr_ids_opt = Some(next_ids);
            }
            s = e;

            if s < end && self.cfg.chunk_pause_ms > 0 {
                tokio::select! {
                    biased;
                    () = wait_shutdown(shutdown) => return Ok(RunOutcome::Interrupted),
                    () = tokio::time::sleep(Duration::from_millis(self.cfg.chunk_pause_ms)) => {}
                }
            }
        }
        Ok(RunOutcome::Completed(stats))
    }

    async fn ch_query<T: for<'de> Deserialize<'de>>(&self, sql: String) -> Result<Vec<T>, String> {
        let body = self
            .http
            .post(&self.cfg.clickhouse_url)
            .basic_auth(
                &self.cfg.clickhouse_user,
                Some(&self.cfg.clickhouse_password),
            )
            .body(sql)
            .send()
            .await
            .map_err(|e| format!("clickhouse: {e}"))?;
        let status = body.status();
        let text = body.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!(
                "clickhouse {status}: {}",
                text.chars().take(300).collect::<String>()
            ));
        }
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).map_err(|e| format!("clickhouse row: {e}")))
            .collect()
    }

    async fn ch_query_event_ids(&self, sql: String) -> Result<HashSet<Uuid>, String> {
        let mut resp = self
            .http
            .post(&self.cfg.clickhouse_url)
            .basic_auth(
                &self.cfg.clickhouse_user,
                Some(&self.cfg.clickhouse_password),
            )
            .body(sql)
            .send()
            .await
            .map_err(|e| format!("clickhouse: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "clickhouse {status}: {}",
                text.chars().take(300).collect::<String>()
            ));
        }
        let mut parser = EventIdStreamParser::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("clickhouse stream: {e}"))?
        {
            parser.feed_chunk(&chunk).await?;
        }
        parser.finish()
    }

    async fn fetch_forward_ids(
        &self,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
    ) -> Result<HashSet<Uuid>, String> {
        let table = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let sql = format!(
            "SELECT event_id \
             FROM {table} FINAL \
             WHERE service = 'mazbri-gateway' \
               AND billable = 1 \
               AND event_id != '' \
               AND timestamp >= toDateTime64('{s}', 9, 'UTC') \
               AND timestamp < toDateTime64('{e}', 9, 'UTC') \
             FORMAT TabSeparated",
            s = ch_ts(s),
            e = ch_ts(e)
        );
        self.ch_query_event_ids(sql).await
    }

    async fn forward_with_ids(
        &self,
        run_id: i64,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        forward_ids: &HashSet<Uuid>,
        stats: &mut RunStats,
    ) -> Result<(), String> {
        stats.billable += i64::try_from(forward_ids.len()).unwrap_or(i64::MAX);
        if forward_ids.is_empty() {
            return Ok(());
        }

        let mut ids: Vec<Uuid> = forward_ids.iter().copied().collect();
        ids.sort_unstable();
        let batch_size = self
            .cfg
            .pg_batch_size
            .clamp(MIN_PG_BATCH_SIZE, MAX_PG_BATCH_SIZE);

        let mut found: HashSet<Uuid> = HashSet::new();
        for batch in ids.chunks(batch_size) {
            let (min_ts, max_ts) = recorded_at_bounds(batch);
            let found_rows = self
                .store
                .find_usage_records_in_range(batch, min_ts, max_ts)
                .await?;
            found.extend(found_rows);
        }

        let missing_candidates: Vec<Uuid> =
            ids.into_iter().filter(|id| !found.contains(id)).collect();
        if missing_candidates.is_empty() {
            return Ok(());
        }

        let mut outbox_info: HashMap<Uuid, (String, Uuid)> = HashMap::new();
        for batch in missing_candidates.chunks(batch_size) {
            for (event_id, status, tenant_id) in self.store.find_outbox_statuses(batch).await? {
                outbox_info.insert(event_id, (status, tenant_id));
            }
        }

        let mut to_reenqueue: Vec<Uuid> = Vec::new();
        for event_id in missing_candidates {
            let (outbox_status, tenant_id) = match outbox_info.get(&event_id) {
                Some((st, tid)) => (Some(st.as_str()), Some(*tid)),
                None => (None, None),
            };
            match classify_forward_event(false, outbox_status) {
                ForwardDisposition::AlreadyRecorded | ForwardDisposition::OutboxInFlight => {}
                ForwardDisposition::OutboxDeadLetter => {
                    stats.dead_letter += 1;
                    warn!(
                        %event_id,
                        tenant_id = ?tenant_id,
                        "reconcile: billable event in usage_outbox dead_letter (awaiting manual resolution)"
                    );
                    self.store
                        .record_anomaly(run_id, "outbox_dead_letter", event_id, None)
                        .await?;
                }
                ForwardDisposition::OutboxOrphanProcessed => {
                    stats.missing += 1;
                    warn!(
                        %event_id,
                        tenant_id = ?tenant_id,
                        "reconcile: orphan processed usage_outbox row without usage_records; recording anomaly and resetting to pending"
                    );
                    self.store
                        .record_anomaly(run_id, "outbox_orphan_processed", event_id, None)
                        .await?;
                    let rec_at = crate::repository::queries::deterministic_recorded_at(event_id);
                    let n = self
                        .store
                        .reset_orphan_processed_outbox(event_id, rec_at)
                        .await?;
                    stats.reenqueued += i64::try_from(n).unwrap_or(0);
                }
                ForwardDisposition::MissingReenqueue => {
                    to_reenqueue.push(event_id);
                }
            }
        }

        if !to_reenqueue.is_empty() {
            self.reenqueue_missing_from_clickhouse(s, e, &to_reenqueue, stats)
                .await?;
        }
        Ok(())
    }

    async fn reenqueue_missing_from_clickhouse(
        &self,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        missing_ids: &[Uuid],
        stats: &mut RunStats,
    ) -> Result<(), String> {
        let table = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let s_str = ch_ts(s);
        let e_str = ch_ts(e);
        let mut handled: HashSet<Uuid> = HashSet::new();

        for chunk in missing_ids.chunks(500) {
            let id_list = format_uuid_in_list(chunk);
            let sql = format!(
                "SELECT event_id, request_id, tenant_id, product_id, method, path, status_code, \
                        request_bytes, response_bytes, intDiv(duration_us, 1000) AS duration_ms, \
                        price, billing_code \
                 FROM {table} FINAL \
                 WHERE service = 'mazbri-gateway' \
                   AND billable = 1 \
                   AND event_id != '' \
                   AND timestamp >= toDateTime64('{s_str}', 9, 'UTC') \
                   AND timestamp < toDateTime64('{e_str}', 9, 'UTC') \
                   AND event_id IN ({id_list}) \
                 FORMAT JSONEachRow"
            );
            let rows: Vec<AccessRow> = self.ch_query(sql).await?;
            for r in rows {
                let Some(event) = rebuild_event(&r) else {
                    warn!(event_id = %r.event_id, "access row not rebuildable; skipped");
                    continue;
                };
                if !handled.insert(event.event_id) {
                    continue;
                }
                stats.missing += 1;
                let n = self.store.enqueue_outbox_event(&event).await?;
                stats.reenqueued += i64::try_from(n).unwrap_or(0);
                if n > 0 {
                    warn!(
                        event_id = %event.event_id,
                        tenant_id = %event.tenant_id,
                        amount = %event.billing_result.amount,
                        "reconcile: billable request missing in billing; re-enqueued to usage_outbox"
                    );
                }
            }
        }
        Ok(())
    }

    async fn reverse(
        &self,
        run_id: i64,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        window: &ReverseWindow<'_>,
        stats: &mut RunStats,
    ) -> Result<(), String> {
        let recs = self.store.list_usage_records_in_slice(s, e).await?;
        if recs.is_empty() {
            return Ok(());
        }

        // Layer 1: zero-I/O 3-slice sliding window check in memory.
        let unmatched_phase1: Vec<(i64, Uuid)> = recs
            .into_iter()
            .filter(|(_, event_id)| {
                !(window.curr.contains(event_id)
                    || window.next.contains(event_id)
                    || window.prev.is_some_and(|p| p.contains(event_id)))
            })
            .collect();
        if unmatched_phase1.is_empty() {
            return Ok(());
        }

        // Layer 2: targeted ±skew_secs lookup for the small unmatched set.
        let table = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let skew = ChronoDuration::seconds(self.cfg.skew_secs.max(0));
        let skew_start = ch_ts(s - skew);
        let skew_end = ch_ts(e + skew);
        let mut seen_skew: HashSet<Uuid> = HashSet::new();
        for chunk in unmatched_phase1.chunks(1000) {
            let id_list = format_pair_uuid_in_list(chunk);
            let sql = format!(
                "SELECT event_id \
                 FROM {table} \
                 WHERE service = 'mazbri-gateway' \
                   AND event_id != '' \
                   AND timestamp >= toDateTime64('{skew_start}', 9, 'UTC') \
                   AND timestamp < toDateTime64('{skew_end}', 9, 'UTC') \
                   AND event_id IN ({id_list}) \
                 FORMAT TabSeparated"
            );
            seen_skew.extend(self.ch_query_event_ids(sql).await?);
        }

        let unmatched: Vec<(i64, Uuid)> = unmatched_phase1
            .into_iter()
            .filter(|(_, event_id)| !seen_skew.contains(event_id))
            .collect();
        if unmatched.is_empty() {
            return Ok(());
        }

        // Layer 3: secondary 72h ClickHouse check for backlog recovery skew before flagging anomalies.
        let mut seen_wide: HashSet<Uuid> = HashSet::new();
        let wide_start = ch_ts(s - ChronoDuration::hours(72));
        let wide_end = ch_ts((e + skew).max(Utc::now()));
        for chunk in unmatched.chunks(200) {
            let id_list = format_pair_uuid_in_list(chunk);
            let wide_sql = format!(
                "SELECT event_id FROM {table} WHERE service = 'mazbri-gateway' \
                 AND event_id != '' \
                 AND timestamp >= toDateTime64('{wide_start}', 9, 'UTC') \
                 AND timestamp < toDateTime64('{wide_end}', 9, 'UTC') \
                 AND event_id IN ({id_list}) FORMAT TabSeparated"
            );
            seen_wide.extend(self.ch_query_event_ids(wide_sql).await?);
        }
        for (usage_id, event_id) in unmatched {
            if seen_wide.contains(&event_id) {
                continue;
            }
            stats.reverse += 1;
            self.store
                .record_anomaly(run_id, "missing_in_access_log", event_id, Some(usage_id))
                .await?;
        }
        Ok(())
    }
}

fn recorded_at_bounds(ids: &[Uuid]) -> (DateTime<Utc>, DateTime<Utc>) {
    let mut iter = ids
        .iter()
        .map(|&id| crate::repository::queries::deterministic_recorded_at(id));
    let first = iter.next().expect("non-empty batch");
    iter.fold((first, first), |(min_ts, max_ts), rec_at| {
        (min_ts.min(rec_at), max_ts.max(rec_at))
    })
}

fn format_uuid_in_list(ids: &[Uuid]) -> String {
    ids.iter()
        .map(|ev| format!("'{ev}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_pair_uuid_in_list(pairs: &[(i64, Uuid)]) -> String {
    pairs
        .iter()
        .map(|(_, ev)| format!("'{ev}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ts(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).single().unwrap_or_else(Utc::now)
}

fn ch_ts(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

fn rebuild_event(r: &AccessRow) -> Option<UsageOutboxEvent> {
    let price = Decimal::from_str(&r.price).ok()?;
    if price < Decimal::ZERO {
        return None;
    }
    Some(UsageOutboxEvent {
        event_id: Uuid::parse_str(&r.event_id).ok()?,
        request_id: r.request_id.clone(),
        tenant_id: Uuid::parse_str(&r.tenant_id).ok()?,
        account_id: None,
        product_id: Some(r.product_id.clone()),
        api_endpoint: r.path.clone(),
        http_method: r.method.clone(),
        response_status: r.status_code,
        request_size: i64::try_from(r.request_bytes).unwrap_or(0),
        response_size: i64::try_from(r.response_bytes).unwrap_or(0),
        billing_service_duration_ms: i32::try_from(r.duration_ms).unwrap_or(i32::MAX),
        billing_result: CalculationResult {
            amount: price,
            units: 1,
            unit_price: price,
            description: format!(
                "reconcile backfill request_id={} endpoint={}",
                r.request_id, r.path
            ),
        },
        billing_code: Some(r.billing_code),
        trace_parent: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use std::sync::Mutex;

    #[derive(Clone, Debug)]
    struct MockRun {
        id: i64,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        status: String,
        started_at: Option<DateTime<Utc>>,
        stats: RunStats,
        error: Option<String>,
    }

    #[derive(Default)]
    struct InMemoryState {
        usage_records: Vec<(i64, Uuid, DateTime<Utc>)>,
        outbox: HashMap<Uuid, (String, Uuid)>,
        anomalies: HashSet<(String, Uuid)>,
        enqueued_events: Vec<UsageOutboxEvent>,
        runs: Vec<MockRun>,
        usage_query_ranges: Vec<(DateTime<Utc>, DateTime<Utc>, usize)>,
    }

    #[derive(Default)]
    struct InMemoryStore {
        state: Mutex<InMemoryState>,
    }

    #[async_trait]
    impl ReconcileStore for InMemoryStore {
        async fn reclaim_stale_running(&self) -> Result<u64, String> {
            Ok(0)
        }

        async fn schedule_watermark(&self) -> Result<Option<DateTime<Utc>>, String> {
            let st = self.state.lock().expect("lock");
            Ok(st
                .runs
                .iter()
                .filter(|r| r.status == "done")
                .map(|r| r.window_end)
                .max())
        }

        async fn schedule_upsert(
            &self,
            _start: DateTime<Utc>,
            _end: DateTime<Utc>,
        ) -> Result<(), String> {
            Ok(())
        }

        async fn claim_run(&self) -> Result<Option<ClaimedRun>, String> {
            let mut st = self.state.lock().expect("lock");
            let Some(run) = st.runs.iter_mut().find(|r| r.status == "requested") else {
                return Ok(None);
            };
            let now = Utc::now();
            run.status = "running".into();
            run.started_at = Some(now);
            Ok(Some((run.id, run.window_start, run.window_end, now)))
        }

        async fn mark_run_done(
            &self,
            id: i64,
            stats: &RunStats,
            started_at: DateTime<Utc>,
        ) -> Result<u64, String> {
            let mut st = self.state.lock().expect("lock");
            let Some(run) = st
                .runs
                .iter_mut()
                .find(|r| r.id == id && r.status == "running" && r.started_at == Some(started_at))
            else {
                return Ok(0);
            };
            run.status = "done".into();
            run.stats = stats.clone();
            Ok(1)
        }

        async fn mark_run_failed(
            &self,
            id: i64,
            err: &str,
            started_at: DateTime<Utc>,
        ) -> Result<u64, String> {
            let mut st = self.state.lock().expect("lock");
            let Some(run) = st
                .runs
                .iter_mut()
                .find(|r| r.id == id && r.status == "running" && r.started_at == Some(started_at))
            else {
                return Ok(0);
            };
            run.status = "failed".into();
            run.error = Some(err.to_string());
            Ok(1)
        }

        async fn release_run_interrupted(
            &self,
            id: i64,
            started_at: DateTime<Utc>,
        ) -> Result<u64, String> {
            let mut st = self.state.lock().expect("lock");
            let Some(run) = st
                .runs
                .iter_mut()
                .find(|r| r.id == id && r.status == "running" && r.started_at == Some(started_at))
            else {
                return Ok(0);
            };
            run.status = "requested".into();
            run.started_at = None;
            Ok(1)
        }

        async fn find_usage_records_in_range(
            &self,
            ids: &[Uuid],
            min_ts: DateTime<Utc>,
            max_ts: DateTime<Utc>,
        ) -> Result<Vec<Uuid>, String> {
            let mut st = self.state.lock().expect("lock");
            st.usage_query_ranges.push((min_ts, max_ts, ids.len()));
            let want: HashSet<Uuid> = ids.iter().copied().collect();
            Ok(st
                .usage_records
                .iter()
                .filter(|(_, ev, rec_at)| {
                    *rec_at >= min_ts && *rec_at <= max_ts && want.contains(ev)
                })
                .map(|(_, ev, _)| *ev)
                .collect())
        }

        async fn find_outbox_statuses(
            &self,
            ids: &[Uuid],
        ) -> Result<Vec<(Uuid, String, Uuid)>, String> {
            let st = self.state.lock().expect("lock");
            Ok(ids
                .iter()
                .filter_map(|id| {
                    st.outbox
                        .get(id)
                        .map(|(status, tid)| (*id, status.clone(), *tid))
                })
                .collect())
        }

        async fn record_anomaly(
            &self,
            _run_id: i64,
            kind: &str,
            event_id: Uuid,
            _usage_record_id: Option<i64>,
        ) -> Result<(), String> {
            let mut st = self.state.lock().expect("lock");
            st.anomalies.insert((kind.to_string(), event_id));
            Ok(())
        }

        async fn reset_orphan_processed_outbox(
            &self,
            event_id: Uuid,
            recorded_at: DateTime<Utc>,
        ) -> Result<u64, String> {
            let mut st = self.state.lock().expect("lock");
            let exists = st
                .usage_records
                .iter()
                .any(|(_, ev, rec_at)| *ev == event_id && *rec_at == recorded_at);
            if exists {
                return Ok(0);
            }
            if let Some((status, _)) = st.outbox.get_mut(&event_id)
                && status == "processed"
            {
                *status = "pending".into();
                return Ok(1);
            }
            Ok(0)
        }

        async fn enqueue_outbox_event(&self, event: &UsageOutboxEvent) -> Result<u64, String> {
            let mut st = self.state.lock().expect("lock");
            if st.outbox.contains_key(&event.event_id) {
                return Ok(0);
            }
            st.outbox
                .insert(event.event_id, ("pending".into(), event.tenant_id));
            st.enqueued_events.push(event.clone());
            Ok(1)
        }

        async fn list_usage_records_in_slice(
            &self,
            start: DateTime<Utc>,
            end: DateTime<Utc>,
        ) -> Result<Vec<(i64, Uuid)>, String> {
            let st = self.state.lock().expect("lock");
            Ok(st
                .usage_records
                .iter()
                .filter(|(_, _, rec_at)| *rec_at >= start && *rec_at < end)
                .map(|(id, ev, _)| (*id, *ev))
                .collect())
        }
    }

    async fn spawn_mock_ch<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = (StatusCode, Body)> + Send + 'static,
    {
        let app = Router::new().route(
            "/",
            post(move |body: String| {
                let handler = handler.clone();
                async move { handler(body).await.into_response() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock clickhouse");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/"), handle)
    }

    fn access_row_json(event_id: Uuid, tenant_id: Uuid) -> String {
        serde_json::json!({
            "event_id": event_id.to_string(),
            "request_id": format!("req-{event_id}"),
            "tenant_id": tenant_id.to_string(),
            "product_id": "8000000001",
            "method": "POST",
            "path": "/verify",
            "status_code": 200,
            "request_bytes": 128,
            "response_bytes": 256,
            "duration_ms": 12,
            "price": "0.015",
            "billing_code": 1
        })
        .to_string()
    }

    #[test]
    fn due_window_only_when_closed() {
        let now = 10 * 3600 + 15 * 60;
        assert_eq!(
            next_due_window(None, now, 3600, 600),
            Some((9 * 3600, 10 * 3600))
        );
        assert_eq!(next_due_window(Some(10 * 3600), now, 3600, 600), None);
        assert_eq!(
            next_due_window(Some(8 * 3600), now, 3600, 600),
            Some((8 * 3600, 9 * 3600))
        );
    }

    #[test]
    fn config_validation_enforces_bounds() {
        assert!(ReconcileConfig::default().validate().is_ok());

        let bad_chunk = ReconcileConfig {
            chunk_secs: 9,
            ..ReconcileConfig::default()
        };
        assert!(bad_chunk.validate().is_err());

        let bad_pause = ReconcileConfig {
            chunk_pause_ms: 1001,
            ..ReconcileConfig::default()
        };
        assert!(bad_pause.validate().is_err());

        for bad_batch in [99, 20_001] {
            let cfg = ReconcileConfig {
                pg_batch_size: bad_batch,
                ..ReconcileConfig::default()
            };
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn rebuild_from_access_row() {
        let r = AccessRow {
            event_id: "8b9ad0d6-6d4f-4bd5-9c1e-0d7f6c3f1a11".into(),
            request_id: "x".into(),
            tenant_id: "fc391546-7925-4139-b06e-6cfe9f3c8a70".into(),
            product_id: "8000000001".into(),
            method: "POST".into(),
            path: "/verify".into(),
            status_code: 200,
            request_bytes: 1,
            response_bytes: 2,
            duration_ms: 3,
            price: "0.001".into(),
            billing_code: 1,
        };
        let e = rebuild_event(&r).expect("rebuild");
        assert_eq!(
            e.billing_result.amount,
            Decimal::from_str("0.001").expect("dec")
        );
        assert_eq!(e.request_id, "x");
        assert!(e.account_id.is_none());
    }

    #[test]
    fn clickhouse_table_whitelist_rejects_injection_and_non_request_logs() {
        assert_eq!(
            validate_clickhouse_table_ident("mazbri_logs.request_logs").expect("default"),
            "mazbri_logs.request_logs"
        );
        assert_eq!(
            validate_clickhouse_table_ident("request_logs").expect("unqualified"),
            "request_logs"
        );
        assert_eq!(
            validate_clickhouse_table_ident("audit_ch_1.request_logs").expect("custom db"),
            "audit_ch_1.request_logs"
        );

        for bad in [
            "",
            " mazbri_logs.request_logs",
            "mazbri_logs.request_logs; DROP TABLE x",
            "mazbri_logs.request_logs --",
            "system.request_logs",
            "system.users",
            "mazbri_logs.other_table",
            "a.b.request_logs",
            "1bad.request_logs",
            "mazbri-logs.request_logs",
        ] {
            assert!(
                validate_clickhouse_table_ident(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn forward_disposition_separates_dead_letter_and_inflight_from_missing() {
        assert_eq!(
            classify_forward_event(true, Some("dead_letter")),
            ForwardDisposition::AlreadyRecorded
        );
        assert_eq!(
            classify_forward_event(false, Some("dead_letter")),
            ForwardDisposition::OutboxDeadLetter
        );
        assert_eq!(
            classify_forward_event(false, Some("pending")),
            ForwardDisposition::OutboxInFlight
        );
        assert_eq!(
            classify_forward_event(false, Some("processing")),
            ForwardDisposition::OutboxInFlight
        );
        assert_eq!(
            classify_forward_event(false, Some("failed")),
            ForwardDisposition::OutboxInFlight
        );
        assert_eq!(
            classify_forward_event(false, None),
            ForwardDisposition::MissingReenqueue
        );
        assert_eq!(
            classify_forward_event(false, Some("processed")),
            ForwardDisposition::OutboxOrphanProcessed
        );
    }

    #[test]
    fn reconcile_sql_invariants_cover_done_watermark_pruning_and_orphan_reset() {
        assert!(SCHEDULE_WATERMARK_SQL.contains("status = 'done'"));
        assert!(SCHEDULE_UPSERT_SQL.contains("billing_reconcile_runs.status = 'failed'"));
        assert!(SCHEDULE_UPSERT_SQL.contains("INTERVAL '5 minutes'"));
        assert!(FORWARD_USAGE_PRUNED_SQL.contains("recorded_at >= $2 AND recorded_at <= $3"));
        assert!(FORWARD_OUTBOX_STATUS_SQL.contains("tenant_id"));
        assert!(CLAIM_RUN_SQL.contains("RETURNING id, window_start, window_end, started_at"));
        assert!(MARK_RUN_DONE_SQL.contains("started_at=$6"));
        assert!(MARK_RUN_FAILED_SQL.contains("started_at=$3"));
        assert!(RELEASE_RUN_INTERRUPTED_SQL.contains("started_at = $2"));
        assert!(
            RESET_ORPHAN_PROCESSED_OUTBOX_SQL
                .contains("WHERE event_id = $1 AND status = 'processed'")
        );
        assert!(RESET_ORPHAN_PROCESSED_OUTBOX_SQL.contains(
            "NOT EXISTS (SELECT 1 FROM usage_records WHERE event_id = $1 AND recorded_at = $2)"
        ));
    }

    #[test]
    fn stale_running_reclaim_uses_15_minute_window() {
        assert!(RECLAIM_STALE_RUNNING_SQL.contains("WHERE status = 'running'"));
        assert!(RECLAIM_STALE_RUNNING_SQL.contains("INTERVAL '15 minutes'"));
        assert!(RECLAIM_STALE_RUNNING_SQL.contains("SET status = 'requested'"));
    }

    #[tokio::test]
    async fn stream_parser_handles_chunk_boundaries_and_rejects_exceptions() {
        let id1 = Uuid::now_v7();
        let id2 = Uuid::now_v7();
        let payload = format!("{id1}\r\n{id2}\n\n");
        let bytes = payload.as_bytes();

        let mut parser = EventIdStreamParser::new();
        // Split right in the middle of UUIDs and CRLF.
        for chunk in bytes.chunks(5) {
            parser.feed_chunk(chunk).await.expect("valid chunk");
        }
        let ids = parser.finish().expect("finish valid stream");
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&id1));
        assert!(ids.contains(&id2));

        // Trailing ClickHouse DB::Exception without trailing newline at EOF must error.
        let mut err_parser = EventIdStreamParser::new();
        let err_body = format!("{id1}\nCode: 241. DB::Exception: Memory limit exceeded");
        for chunk in err_body.as_bytes().chunks(7) {
            err_parser.feed_chunk(chunk).await.expect("prefix ok");
        }
        assert!(err_parser.finish().is_err());

        // Split multi-byte UTF-8 error message across chunks must be decoded cleanly and rejected.
        let mut utf8_parser = EventIdStreamParser::new();
        let utf8_err = "错误异常信息\n".as_bytes();
        utf8_parser
            .feed_chunk(&utf8_err[..2])
            .await
            .expect("partial");
        assert!(utf8_parser.feed_chunk(&utf8_err[2..]).await.is_err());

        // Overlong line (> 4096 bytes) must error immediately without OOM.
        let mut long_parser = EventIdStreamParser::new();
        let oversized = vec![b'a'; MAX_CH_LINE_BYTES + 1];
        assert!(long_parser.feed_chunk(&oversized).await.is_err());
    }

    #[tokio::test]
    async fn forward_two_phase_skips_phase2_when_zero_missing() {
        let recorded_v7 = Uuid::now_v7();
        let recorded_v4 = Uuid::new_v4();

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            for (idx, id) in [(1, recorded_v7), (2, recorded_v4)] {
                st.usage_records.push((
                    idx,
                    id,
                    crate::repository::queries::deterministic_recorded_at(id),
                ));
            }
        }

        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_srv = Arc::clone(&queries);
        let (ch_url, srv) = spawn_mock_ch(move |sql| {
            let queries_srv = Arc::clone(&queries_srv);
            async move {
                queries_srv.lock().expect("lock").push(sql);
                (StatusCode::OK, Body::empty())
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            chunk_pause_ms: 0,
            pg_batch_size: 100,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store).expect("job");

        let mut stats = RunStats::default();
        let ids: HashSet<Uuid> = [recorded_v7, recorded_v4].into_iter().collect();
        job.forward_with_ids(1, ts(1_700_000_000), ts(1_700_000_060), &ids, &mut stats)
            .await
            .expect("forward zero missing");
        assert_eq!(stats.billable, 2);
        assert_eq!(stats.missing, 0);
        assert!(queries.lock().expect("lock").is_empty());
        srv.abort();
    }

    #[tokio::test]
    async fn forward_two_phase_handles_all_dispositions() {
        let tenant_id = Uuid::new_v4();
        let recorded_v7 = Uuid::now_v7();
        let inflight_failed = Uuid::now_v7();
        let dead_letter = Uuid::now_v7();
        let orphan_processed = Uuid::now_v7();
        let missing_reenqueue = Uuid::now_v7();

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            st.usage_records.push((
                1,
                recorded_v7,
                crate::repository::queries::deterministic_recorded_at(recorded_v7),
            ));
            st.outbox
                .insert(inflight_failed, ("failed".into(), tenant_id));
            st.outbox
                .insert(dead_letter, ("dead_letter".into(), tenant_id));
            st.outbox
                .insert(orphan_processed, ("processed".into(), tenant_id));
        }

        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_srv = Arc::clone(&queries);
        let (ch_url, srv) = spawn_mock_ch(move |sql| {
            let queries_srv = Arc::clone(&queries_srv);
            async move {
                queries_srv.lock().expect("lock").push(sql.clone());
                let row = access_row_json(missing_reenqueue, tenant_id);
                (StatusCode::OK, Body::from(format!("{row}\n{row}\n")))
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            chunk_pause_ms: 0,
            pg_batch_size: 100,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone()).expect("job");

        let s = ts(1_700_000_000);
        let e = ts(1_700_000_060);
        let mut stats = RunStats::default();
        let all_ids: HashSet<Uuid> = [
            recorded_v7,
            inflight_failed,
            dead_letter,
            orphan_processed,
            missing_reenqueue,
        ]
        .into_iter()
        .collect();
        job.forward_with_ids(1, s, e, &all_ids, &mut stats)
            .await
            .expect("forward mixed");

        assert_eq!(stats.billable, 5);
        assert_eq!(stats.dead_letter, 1);
        assert_eq!(stats.missing, 2);
        assert_eq!(stats.reenqueued, 2);

        let recorded_queries = queries.lock().expect("lock");
        assert_eq!(recorded_queries.len(), 1);
        let q = &recorded_queries[0];
        assert!(q.contains("FROM mazbri_logs.request_logs FINAL"));
        assert!(q.contains(&ch_ts(s)));
        assert!(q.contains(&ch_ts(e)));
        assert!(q.contains(&missing_reenqueue.to_string()));
        assert!(!q.contains(&dead_letter.to_string()));
        assert!(!q.contains(&orphan_processed.to_string()));
        assert!(!q.contains(&inflight_failed.to_string()));

        let st = store.state.lock().expect("lock");
        assert!(
            st.anomalies
                .contains(&("outbox_dead_letter".into(), dead_letter))
        );
        assert!(
            st.anomalies
                .contains(&("outbox_orphan_processed".into(), orphan_processed))
        );
        assert_eq!(
            st.outbox.get(&orphan_processed).map(|(s, _)| s.as_str()),
            Some("pending")
        );
        assert_eq!(st.enqueued_events.len(), 1);
        assert_eq!(st.enqueued_events[0].event_id, missing_reenqueue);
        srv.abort();
    }

    #[tokio::test]
    async fn reverse_three_slice_window_and_layered_fallbacks() {
        let s = ts(1_700_000_060);
        let e = ts(1_700_000_120);

        let in_prev = Uuid::now_v7();
        let in_curr = Uuid::now_v7();
        let in_next = Uuid::now_v7();
        let in_skew = Uuid::now_v7();
        let in_wide = Uuid::now_v7();
        let truly_missing = Uuid::now_v7();

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            for (i, id) in [in_prev, in_curr, in_next].into_iter().enumerate() {
                st.usage_records.push((
                    i64::try_from(i + 1).expect("id"),
                    id,
                    s + ChronoDuration::seconds(10),
                ));
            }
        }

        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_srv = Arc::clone(&queries);
        let (ch_url, srv) = spawn_mock_ch(move |sql| {
            let queries_srv = Arc::clone(&queries_srv);
            async move {
                queries_srv.lock().expect("lock").push(sql.clone());
                if sql.contains(&ch_ts(s - ChronoDuration::seconds(300))) {
                    (StatusCode::OK, Body::from(format!("{in_skew}\n")))
                } else if sql.contains(&ch_ts(s - ChronoDuration::hours(72))) {
                    (StatusCode::OK, Body::from(format!("{in_wide}\n")))
                } else {
                    (StatusCode::OK, Body::empty())
                }
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            skew_secs: 300,
            chunk_pause_ms: 0,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone()).expect("job");

        let prev: HashSet<Uuid> = [in_prev].into_iter().collect();
        let curr: HashSet<Uuid> = [in_curr].into_iter().collect();
        let next: HashSet<Uuid> = [in_next].into_iter().collect();
        let win = ReverseWindow {
            prev: Some(&prev),
            curr: &curr,
            next: &next,
        };

        // Case 1: all records hit [prev, curr, next] in memory -> 0 ClickHouse queries.
        let mut stats0 = RunStats::default();
        job.reverse(1, s, e, &win, &mut stats0)
            .await
            .expect("reverse memory hit");
        assert_eq!(stats0.reverse, 0);
        assert!(queries.lock().expect("lock").is_empty());

        // Case 2: add skew, 72h, and truly missing records.
        {
            let mut st = store.state.lock().expect("lock");
            st.usage_records
                .push((10, in_skew, s + ChronoDuration::seconds(20)));
            st.usage_records
                .push((11, in_wide, s + ChronoDuration::seconds(30)));
            st.usage_records
                .push((12, truly_missing, s + ChronoDuration::seconds(40)));
        }
        let mut stats1 = RunStats::default();
        job.reverse(1, s, e, &win, &mut stats1)
            .await
            .expect("reverse fallback");
        assert_eq!(stats1.reverse, 1);

        let recorded = queries.lock().expect("lock");
        assert_eq!(recorded.len(), 2);
        assert!(recorded[0].contains("FORMAT TabSeparated"));
        assert!(recorded[0].contains(&in_skew.to_string()));
        assert!(!recorded[0].contains(&in_curr.to_string()));
        assert!(recorded[1].contains(&in_wide.to_string()));
        assert!(!recorded[1].contains(&in_skew.to_string()));

        let st = store.state.lock().expect("lock");
        assert_eq!(st.anomalies.len(), 1);
        assert!(
            st.anomalies
                .contains(&("missing_in_access_log".into(), truly_missing))
        );

        srv.abort();
    }

    #[tokio::test]
    async fn shutdown_interrupts_immediately_and_lease_fence_prevents_stale_overwrite() {
        let s = ts(1_700_000_000);
        let e = ts(1_700_000_120);

        let (ch_url, srv) = spawn_mock_ch(move |_sql| async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            (StatusCode::OK, Body::empty())
        })
        .await;

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            st.runs.push(MockRun {
                id: 7,
                window_start: s,
                window_end: e,
                status: "requested".into(),
                started_at: None,
                stats: RunStats::default(),
                error: None,
            });
        }

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            chunk_secs: 60,
            chunk_pause_ms: 0,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone()).expect("job");

        let (tx, mut rx) = watch::channel(false);
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(true);
        });

        let started = std::time::Instant::now();
        job.tick(&mut rx).await.expect("interrupted tick");
        trigger.await.expect("trigger");
        assert!(started.elapsed() < Duration::from_secs(1));

        {
            let st = store.state.lock().expect("lock");
            assert_eq!(st.runs[0].status, "requested");
            assert!(st.runs[0].started_at.is_none());
        }

        // Optimistic lease fence: if another instance reclaimed and re-claimed with a newer started_at,
        // stale release/done must NOT overwrite the new lease holder.
        let old_started = ts(1_700_000_000);
        let new_started = ts(1_700_001_000);
        {
            let mut st = store.state.lock().expect("lock");
            st.runs[0].status = "running".into();
            st.runs[0].started_at = Some(new_started);
        }
        assert_eq!(
            store
                .release_run_interrupted(7, old_started)
                .await
                .expect("release"),
            0
        );
        assert_eq!(
            store
                .mark_run_done(7, &RunStats::default(), old_started)
                .await
                .expect("done"),
            0
        );
        {
            let st = store.state.lock().expect("lock");
            assert_eq!(st.runs[0].status, "running");
            assert_eq!(st.runs[0].started_at, Some(new_started));
        }

        srv.abort();
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL and ClickHouse via MAZBRI_BILLING_TEST_DATABASE_URL / MAZBRI_TEST_CLICKHOUSE_URL"]
    async fn reconcile_job_l1_l2_l3_closure_end_to_end() {
        let pg_url = std::env::var("MAZBRI_BILLING_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://postgres:postgres@127.0.0.1:5432/mazbri_billing".to_string()
        });
        let ch_url = std::env::var("MAZBRI_TEST_CLICKHOUSE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string());
        let pool = sqlx::PgPool::connect(&pg_url)
            .await
            .expect("connect billing postgres");
        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::new(cfg, pool).expect("construct ReconcileJob");
        let (_tx, mut rx) = watch::channel(false);
        job.tick(&mut rx)
            .await
            .expect("run reconcile tick against live PG + CH");
    }
}
