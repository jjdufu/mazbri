//! L3 billing reconciliation: `ClickHouse` `request_logs` (receivable, `billable = 1`) vs
//! `ClickHouse` `billing_charges` (settled receipts) with targeted `PostgreSQL` `billing_event_dedup`
//! PK verification and self-heal.
//!
//! For a closed window `[start, end)` (`end <= now - close_lag_secs`,
//! `start - skew_secs >= dedup_lower_bound`), after verifying receipt completeness against
//! `billing_pipeline_minute_stats` + `system.kafka_consumers`, processed in up to 1-hour spans
//! partitioned into 4 `cityHash64(event_id)` buckets via a single-pass bitmask `GROUP BY`:
//! * bit 0 (`1`): gateway `request_logs` in `[s, e)` with `billable = 1`
//! * bit 1 (`2`): gateway `request_logs` in `[s - skew, e + skew)` (all rows, ignoring `billable`)
//! * bit 2 (`4`): `billing_charges` in `[s, e)`
//! * bit 3 (`8`): `billing_charges` in `[s - skew, e + skew)`
//!
//! Each bucket emits `C\t<billable_count>`, forward diffs `F\t<event_id>` (`bit0 & !bit3`), and
//! reverse diffs `R\t<event_id>` (`bit2 & !bit1`) in one scan without redundant `FINAL`:
//! * forward:
//!   1. Exact CH recheck over `[min(recorded_at), max(recorded_at)]` drops slow requests (> skew).
//!   2. PG `billing_event_dedup` PK lookup: rows present in PG are already charged and only
//!      missing CH receipts -> backfilled to `mazbri-billing-charges` (`source = 'heal'`,
//!      `version = (1 << 48) | recorded_at_ms`), NEVER re-debited.
//!   3. PG `usage_outbox` lookup: `pending`/`processing`/`failed` skipped; `dead_letter` recorded
//!      as `outbox_dead_letter`; `processed` without dedup row recorded as `outbox_orphan_processed`
//!      and reset to `pending` (after event-level `recorded_at >= lower_bound` check).
//!   4. Remaining missing events checked against `recorded_at >= lower_bound`, rebuilt from
//!      `request_logs FINAL`, and idempotently inserted into `usage_outbox`.
//! * reverse: 72h wide CH recheck without `billable` filter; remaining anomalies recorded in
//!   `billing_reconcile_anomalies(run_id, kind, event_id)`.

use crate::calculator::CalculationResult;
use crate::charge_publisher::{ChargeHealPublisher, ChargeReceipt};
use crate::repository::queries::deterministic_recorded_at;
use crate::rollup::{DEFAULT_DEDUP_RETENTION_DAYS, ceil_utc_minute, floor_utc_minute};
use crate::service::{ServedBy, UsageOutboxEvent};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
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

const ALLOWED_REQUEST_LOGS_TABLE: &str = "request_logs";
const ALLOWED_BILLING_CHARGES_TABLE: &str = "billing_charges";
const FORBIDDEN_CH_SCHEMAS: &[&str] = &["system", "information_schema", "INFORMATION_SCHEMA"];

const CH_RECONCILE_SETTINGS: &str = "SETTINGS max_memory_usage = 2147483648, max_threads = 4";
const CH_RECONCILE_BUCKET_SETTINGS: &str = "SETTINGS max_memory_usage = 536870912, max_bytes_before_external_group_by = 157286400, max_threads = 4";
const RECONCILE_HASH_BUCKETS: u8 = 4;
const RECONCILE_HASH_BUCKET_MASK: u8 = RECONCILE_HASH_BUCKETS - 1;
const MAX_BUCKET_WINDOW_SECS: i64 = 3_600;
const MAX_CH_LINE_BYTES: usize = 4096;
const YIELD_EVERY_LINES: usize = 4096;
const MIN_CHUNK_SECS: i64 = 10;
const MAX_CHUNK_PAUSE_MS: u64 = 1000;
const MIN_PG_BATCH_SIZE: usize = 100;
const MAX_PG_BATCH_SIZE: usize = 20_000;
const MIN_MAX_CATCHUP_SECS: i64 = 3600;
const MIN_MAX_DEFER_SECS: i64 = 60;
const KAFKA_EXCEPTION_RECENT_SECS: i64 = 120;

fn validate_ch_table_for<'a>(
    table: &'a str,
    expected_name: &str,
    field_label: &str,
) -> Result<&'a str, String> {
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
        return Err(format!(
            "{field_label} must be a non-empty identifier without whitespace"
        ));
    }
    let parts: Vec<&str> = table.split('.').collect();
    match parts.as_slice() {
        [tbl] => {
            if !valid_ident(tbl) || *tbl != expected_name {
                return Err(format!(
                    "{field_label} '{table}' is not in identifier whitelist ({expected_name})"
                ));
            }
        }
        [schema, tbl] => {
            if !valid_ident(schema)
                || FORBIDDEN_CH_SCHEMAS
                    .iter()
                    .any(|s| schema.eq_ignore_ascii_case(s))
                || !valid_ident(tbl)
                || *tbl != expected_name
            {
                return Err(format!(
                    "{field_label} '{table}' is not in identifier whitelist (<schema>.{expected_name})"
                ));
            }
        }
        _ => {
            return Err(format!(
                "{field_label} '{table}' must be '{expected_name}' or '<schema>.{expected_name}'"
            ));
        }
    }
    Ok(table)
}

fn schema_of_table(table: &str) -> Option<&str> {
    table.split_once('.').map(|(schema, _)| schema)
}

/// Validate that `table` is a safe `ClickHouse` identifier targeting `request_logs`.
///
/// # Errors
///
/// Returns an error string when `table` is invalid, targets a forbidden schema, or is not `request_logs`.
pub fn validate_clickhouse_table_ident(table: &str) -> Result<&str, String> {
    validate_ch_table_for(table, ALLOWED_REQUEST_LOGS_TABLE, "clickhouse_table")
}

/// Validate that `table` is a safe `ClickHouse` identifier targeting `billing_charges`.
///
/// # Errors
///
/// Returns an error string when `table` is invalid, targets a forbidden schema, or is not `billing_charges`.
pub fn validate_clickhouse_charges_table_ident(table: &str) -> Result<&str, String> {
    validate_ch_table_for(
        table,
        ALLOWED_BILLING_CHARGES_TABLE,
        "clickhouse_charges_table",
    )
}

const SCHEDULE_WATERMARK_SQL: &str = "SELECT max(window_end) FROM billing_reconcile_runs \
     WHERE trigger = 'schedule' AND status = 'done'";

const SCHEDULE_UPSERT_SQL: &str = "INSERT INTO billing_reconcile_runs (window_start, window_end, trigger, status) \
     VALUES ($1, $2, 'schedule', 'requested') \
     ON CONFLICT (window_start, window_end) WHERE trigger = 'schedule' \
     DO UPDATE SET status = 'requested', error = NULL \
     WHERE billing_reconcile_runs.status = 'failed' \
       AND billing_reconcile_runs.finished_at < NOW() - INTERVAL '5 minutes'";

const DEDUP_LOWER_BOUND_SQL: &str =
    "SELECT (((NOW() AT TIME ZONE 'UTC')::date - $1::int)::timestamp AT TIME ZONE 'UTC')";

const FORWARD_DEDUP_PRUNED_SQL: &str = "SELECT event_id, tenant_id, recorded_at, billable_amount \
     FROM billing_event_dedup \
     WHERE recorded_at >= $2 AND recorded_at <= $3 AND event_id = ANY($1)";

const FORWARD_OUTBOX_STATUS_SQL: &str =
    "SELECT event_id, status::text, tenant_id FROM usage_outbox WHERE event_id = ANY($1)";

const RESET_ORPHAN_PROCESSED_OUTBOX_SQL: &str = "UPDATE usage_outbox \
     SET status = 'pending', retry_count = 0, next_attempt_at = NOW(), processed_at = NULL, \
         error_message = 'reconcile: reset orphan processed row', updated_at = NOW() \
     WHERE event_id = $1 AND status = 'processed' \
       AND NOT EXISTS (SELECT 1 FROM billing_event_dedup WHERE event_id = $1 AND recorded_at = $2)";

const PG_MINUTE_USAGE_STATS_SQL: &str = "SELECT bucket_1m, SUM(usage_count)::bigint AS usage_count \
     FROM billing_pipeline_minute_stats \
     WHERE bucket_1m >= $1 AND bucket_1m < $2 \
     GROUP BY bucket_1m";

#[derive(Debug, Clone)]
struct DedupRecord {
    event_id: Uuid,
    tenant_id: Uuid,
    recorded_at: DateTime<Utc>,
    billable_amount: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardDisposition {
    AlreadyRecorded,
    OutboxDeadLetter,
    OutboxInFlight,
    OutboxOrphanProcessed,
    MissingReenqueue,
}

fn classify_forward_event(in_dedup: bool, outbox_status: Option<&str>) -> ForwardDisposition {
    if in_dedup {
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
    /// Max allowed catchup age (seconds) for schedule watermark before fail-closed alert.
    pub max_catchup_secs: i64,
    /// Max seconds to defer a run when CH `billing_charges` lags PG while Kafka consumer is healthy.
    pub max_defer_secs: i64,
    pub clickhouse_url: String,
    pub clickhouse_user: String,
    pub clickhouse_password: String,
    pub clickhouse_table: String,
    pub clickhouse_charges_table: String,
}

impl ReconcileConfig {
    /// Validate reconcile configuration bounds and `ClickHouse` table identifiers.
    ///
    /// # Errors
    ///
    /// Returns an error string when any parameter is outside its safe operating range.
    pub fn validate(&self) -> Result<(), String> {
        let req_tbl = validate_clickhouse_table_ident(&self.clickhouse_table)?;
        let chg_tbl = validate_clickhouse_charges_table_ident(&self.clickhouse_charges_table)?;
        if schema_of_table(req_tbl) != schema_of_table(chg_tbl) {
            return Err(format!(
                "reconcile clickhouse_table ('{req_tbl}') and clickhouse_charges_table ('{chg_tbl}') must use the same schema"
            ));
        }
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
        if self.max_catchup_secs < MIN_MAX_CATCHUP_SECS {
            return Err(format!(
                "reconcile.max_catchup_secs must be >= {MIN_MAX_CATCHUP_SECS} (got {})",
                self.max_catchup_secs
            ));
        }
        if self.max_defer_secs < MIN_MAX_DEFER_SECS {
            return Err(format!(
                "reconcile.max_defer_secs must be >= {MIN_MAX_DEFER_SECS} (got {})",
                self.max_defer_secs
            ));
        }
        Ok(())
    }

    fn clickhouse_database(&self) -> &str {
        schema_of_table(&self.clickhouse_charges_table).unwrap_or("default")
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
            .field("max_catchup_secs", &self.max_catchup_secs)
            .field("max_defer_secs", &self.max_defer_secs)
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
            .field("clickhouse_charges_table", &self.clickhouse_charges_table)
            .finish()
    }
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_secs: 3600,
            close_lag_secs: 600,
            chunk_secs: 300,
            skew_secs: 300,
            poll_secs: 5,
            chunk_pause_ms: 50,
            pg_batch_size: 5000,
            max_catchup_secs: 86_400,
            max_defer_secs: 900,
            clickhouse_url: String::new(),
            clickhouse_user: "default".into(),
            clickhouse_password: String::new(),
            clickhouse_table: "mazbri_logs.request_logs".into(),
            clickhouse_charges_table: "mazbri_logs.billing_charges".into(),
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
    #[serde(default)]
    served_by: String,
}

#[derive(Debug, Deserialize)]
struct HealMetaRow {
    #[serde(rename = "event_id")]
    event: String,
    #[serde(rename = "request_id")]
    request: String,
    #[serde(rename = "product_id")]
    product: String,
}

fn de_u64_from_str_or_num<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Num(u64),
        Str(String),
    }
    match NumOrStr::deserialize(deserializer)? {
        NumOrStr::Num(v) => Ok(v),
        NumOrStr::Str(s) => s.trim().parse::<u64>().map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Deserialize)]
struct KafkaConsumerHealthRow {
    #[serde(deserialize_with = "de_u64_from_str_or_num")]
    consumer_rows: u64,
    #[serde(deserialize_with = "de_u64_from_str_or_num")]
    assigned_partitions: u64,
    #[serde(deserialize_with = "de_u64_from_str_or_num")]
    last_exception_epoch: u64,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct RunStats {
    billable: i64,
    missing: i64,
    reenqueued: i64,
    healed: i64,
    dead_letter: i64,
    reverse: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum RunOutcome {
    Completed(RunStats),
    Deferred,
    Interrupted,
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
    async fn dedup_lower_bound(&self, retention_days: i32) -> Result<DateTime<Utc>, String>;
    async fn find_dedup_records_in_range(
        &self,
        ids: &[Uuid],
        min_ts: DateTime<Utc>,
        max_ts: DateTime<Utc>,
    ) -> Result<Vec<DedupRecord>, String>;
    async fn find_outbox_statuses(&self, ids: &[Uuid])
    -> Result<Vec<(Uuid, String, Uuid)>, String>;
    async fn record_anomaly(&self, run_id: i64, kind: &str, event_id: Uuid) -> Result<(), String>;
    async fn reset_orphan_processed_outbox(
        &self,
        event_id: Uuid,
        recorded_at: DateTime<Utc>,
    ) -> Result<u64, String>;
    async fn enqueue_outbox_event(&self, event: &UsageOutboxEvent) -> Result<u64, String>;
    async fn minute_usage_counts(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<i64, i64>, String>;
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

    async fn dedup_lower_bound(&self, retention_days: i32) -> Result<DateTime<Utc>, String> {
        sqlx::query_scalar(DEDUP_LOWER_BOUND_SQL)
            .bind(retention_days.max(1))
            .fetch_one(&self.db)
            .await
            .map_err(|e| e.to_string())
    }

    async fn find_dedup_records_in_range(
        &self,
        ids: &[Uuid],
        min_ts: DateTime<Utc>,
        max_ts: DateTime<Utc>,
    ) -> Result<Vec<DedupRecord>, String> {
        let rows: Vec<(Uuid, Uuid, DateTime<Utc>, Decimal)> =
            sqlx::query_as(FORWARD_DEDUP_PRUNED_SQL)
                .bind(ids)
                .bind(min_ts)
                .bind(max_ts)
                .fetch_all(&self.db)
                .await
                .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(
                |(event_id, tenant_id, recorded_at, billable_amount)| DedupRecord {
                    event_id,
                    tenant_id,
                    recorded_at,
                    billable_amount,
                },
            )
            .collect())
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

    async fn record_anomaly(&self, run_id: i64, kind: &str, event_id: Uuid) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO billing_reconcile_anomalies (run_id, kind, event_id) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (kind, event_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(kind)
        .bind(event_id)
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

    async fn minute_usage_counts(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<i64, i64>, String> {
        let rows: Vec<(DateTime<Utc>, i64)> = sqlx::query_as(PG_MINUTE_USAGE_STATS_SQL)
            .bind(start)
            .bind(end)
            .fetch_all(&self.db)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(bucket, cnt)| (bucket.timestamp(), cnt))
            .collect())
    }
}

struct LineStreamBuffer {
    buf: Vec<u8>,
    since_yield: usize,
}

impl LineStreamBuffer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
            since_yield: 0,
        }
    }

    async fn feed_chunk<F>(&mut self, mut rest: &[u8], mut on_line: F) -> Result<(), String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            let piece = &rest[..pos];
            if self.buf.len().saturating_add(piece.len()) > MAX_CH_LINE_BYTES {
                return Err(format!(
                    "clickhouse stream line exceeds {MAX_CH_LINE_BYTES} bytes"
                ));
            }
            if self.buf.is_empty() {
                on_line(piece)?;
            } else {
                self.buf.extend_from_slice(piece);
                let line = std::mem::take(&mut self.buf);
                let res = on_line(&line);
                self.buf = line;
                self.buf.clear();
                res?;
            }
            self.since_yield += 1;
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

    fn finish<F>(&mut self, mut on_line: F) -> Result<(), String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if !self.buf.is_empty() {
            let tail = std::mem::take(&mut self.buf);
            on_line(&tail)?;
        }
        Ok(())
    }
}

struct EventIdStreamParser {
    lines: LineStreamBuffer,
    ids: HashSet<Uuid>,
}

impl EventIdStreamParser {
    fn new() -> Self {
        Self {
            lines: LineStreamBuffer::new(),
            ids: HashSet::new(),
        }
    }

    fn parse_line(ids: &mut HashSet<Uuid>, bytes: &[u8]) -> Result<(), String> {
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
        ids.insert(id);
        Ok(())
    }

    async fn feed_chunk(&mut self, rest: &[u8]) -> Result<(), String> {
        let ids = &mut self.ids;
        self.lines
            .feed_chunk(rest, |line| Self::parse_line(ids, line))
            .await
    }

    fn finish(mut self) -> Result<HashSet<Uuid>, String> {
        let ids = &mut self.ids;
        self.lines.finish(|line| Self::parse_line(ids, line))?;
        Ok(self.ids)
    }
}

#[derive(Debug, Default)]
struct BucketReconcileDiff {
    billable: i64,
    forward_diff: HashSet<Uuid>,
    reverse_diff: HashSet<Uuid>,
}

struct BucketDiffStreamParser {
    lines: LineStreamBuffer,
    diff: BucketReconcileDiff,
    saw_count: bool,
}

impl BucketDiffStreamParser {
    fn new() -> Self {
        Self {
            lines: LineStreamBuffer::new(),
            diff: BucketReconcileDiff::default(),
            saw_count: false,
        }
    }

    fn parse_line(
        diff: &mut BucketReconcileDiff,
        saw_count: &mut bool,
        bytes: &[u8],
    ) -> Result<(), String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| format!("clickhouse stream invalid utf-8: {e}"))?;
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(());
        }
        let (kind, payload) = trimmed.split_once('\t').ok_or_else(|| {
            let preview: String = trimmed.chars().take(120).collect();
            format!("clickhouse reconcile stream malformed row '{preview}'")
        })?;
        match kind {
            "C" => {
                if *saw_count {
                    return Err("clickhouse reconcile stream duplicate count row".to_string());
                }
                let cnt = payload.parse::<i64>().map_err(|e| {
                    let preview: String = payload.chars().take(120).collect();
                    format!("clickhouse reconcile stream invalid count '{preview}': {e}")
                })?;
                if cnt < 0 {
                    return Err(format!("clickhouse reconcile stream negative count {cnt}"));
                }
                diff.billable = cnt;
                *saw_count = true;
            }
            "F" => {
                let id = Uuid::parse_str(payload).map_err(|e| {
                    let preview: String = payload.chars().take(120).collect();
                    format!("clickhouse stream invalid forward event_id '{preview}': {e}")
                })?;
                diff.forward_diff.insert(id);
            }
            "R" => {
                let id = Uuid::parse_str(payload).map_err(|e| {
                    let preview: String = payload.chars().take(120).collect();
                    format!("clickhouse stream invalid reverse event_id '{preview}': {e}")
                })?;
                diff.reverse_diff.insert(id);
            }
            other => {
                let preview: String = other.chars().take(32).collect();
                return Err(format!(
                    "clickhouse reconcile stream unexpected kind '{preview}'"
                ));
            }
        }
        Ok(())
    }

    async fn feed_chunk(&mut self, rest: &[u8]) -> Result<(), String> {
        let diff = &mut self.diff;
        let saw_count = &mut self.saw_count;
        self.lines
            .feed_chunk(rest, |line| Self::parse_line(diff, saw_count, line))
            .await
    }

    fn finish(mut self) -> Result<BucketReconcileDiff, String> {
        let diff = &mut self.diff;
        let saw_count = &mut self.saw_count;
        self.lines
            .finish(|line| Self::parse_line(diff, saw_count, line))?;
        if !self.saw_count {
            return Err("clickhouse reconcile stream missing count row".to_string());
        }
        Ok(self.diff)
    }
}

pub struct ReconcileJob {
    cfg: ReconcileConfig,
    dedup_retention_days: i32,
    store: Arc<dyn ReconcileStore>,
    heal_publisher: Option<Arc<dyn ChargeHealPublisher>>,
    deferred_since: Mutex<HashMap<i64, DateTime<Utc>>>,
    http: reqwest::Client,
}

/// Floor `t` to a multiple of `step` seconds.
#[must_use]
pub fn align_down(t: i64, step: i64) -> i64 {
    let step = step.max(1);
    t.div_euclid(step) * step
}

/// Next scheduled window after `last_end` (or the latest closed window), if closed at `now`.
///
/// # Errors
///
/// Fails closed if `last_end` is older than `now - max_catchup_secs`.
pub fn next_due_window(
    last_end: Option<i64>,
    now: i64,
    window: i64,
    lag: i64,
    max_catchup_secs: i64,
) -> Result<Option<(i64, i64)>, String> {
    let window = window.max(60);
    if let Some(le) = last_end
        && le < now - max_catchup_secs.max(MIN_MAX_CATCHUP_SECS)
    {
        return Err(format!(
            "reconcile schedule watermark {} is older than max_catchup_secs ({}s before {}); manual intervention required",
            ts(le),
            max_catchup_secs,
            ts(now)
        ));
    }
    let closed_until = align_down(now - lag, window);
    let start = last_end.unwrap_or(closed_until - window);
    let end = start + window;
    Ok((end <= closed_until).then_some((start, end)))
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

    #[must_use]
    pub fn with_dedup_retention_days(mut self, days: i32) -> Self {
        self.dedup_retention_days = days.max(1);
        self
    }

    #[must_use]
    pub fn with_heal_publisher(mut self, publisher: Arc<dyn ChargeHealPublisher>) -> Self {
        self.heal_publisher = Some(publisher);
        self
    }

    fn with_store(cfg: ReconcileConfig, store: Arc<dyn ReconcileStore>) -> Result<Self, String> {
        cfg.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("failed to build reconcile HTTP client: {e}"))?;
        Ok(Self {
            cfg,
            dedup_retention_days: DEFAULT_DEDUP_RETENTION_DAYS,
            store,
            heal_publisher: None,
            deferred_since: Mutex::new(HashMap::new()),
            http,
        })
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
                dedup_retention_days = self.dedup_retention_days,
                "billing reconcile job started (ClickHouse 4-bucket bitmask + PG dedup heal)"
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
                    self.clear_deferred(id);
                    let updated = self.store.mark_run_done(id, &s, started_at).await?;
                    info!(
                        run_id = id,
                        updated,
                        billable = s.billable,
                        missing = s.missing,
                        reenqueued = s.reenqueued,
                        healed = s.healed,
                        dead_letter = s.dead_letter,
                        reverse = s.reverse,
                        "reconcile run done"
                    );
                }
                Ok(RunOutcome::Deferred) => {
                    let released = self.store.release_run_interrupted(id, started_at).await?;
                    info!(
                        run_id = id,
                        released,
                        "reconcile run deferred waiting for billing_charges completeness; released to requested"
                    );
                    break;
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
                    self.clear_deferred(id);
                    error!(run_id = id, error = %e, "reconcile run failed");
                    let _ = self.store.mark_run_failed(id, &e, started_at).await?;
                }
            }
        }
        Ok(())
    }

    fn clear_deferred(&self, run_id: i64) {
        if let Ok(mut map) = self.deferred_since.lock() {
            map.remove(&run_id);
        }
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
        let due = next_due_window(
            last.map(|t| t.timestamp()),
            now,
            self.cfg.window_secs,
            self.cfg.close_lag_secs,
            self.cfg.max_catchup_secs,
        )?;
        if let Some((s, e)) = due {
            let start = ts(s);
            let end = ts(e);
            let lower_bound = self
                .store
                .dedup_lower_bound(self.dedup_retention_days)
                .await?;
            self.ensure_window_in_dedup_retention(start, lower_bound)?;
            self.store.schedule_upsert(start, end).await?;
        }
        Ok(())
    }

    fn ensure_window_in_dedup_retention(
        &self,
        window_start: DateTime<Utc>,
        lower_bound: DateTime<Utc>,
    ) -> Result<(), String> {
        let skew = ChronoDuration::seconds(self.cfg.skew_secs.max(0));
        let earliest_needed = window_start - skew;
        if earliest_needed < lower_bound {
            return Err(format!(
                "reconcile window_start - skew_secs ({earliest_needed}) precedes billing_event_dedup retention lower_bound ({lower_bound}); fail-closed"
            ));
        }
        Ok(())
    }

    async fn claim(&self) -> Result<Option<ClaimedRun>, String> {
        self.store.claim_run().await
    }

    /// Verify CH `billing_charges` minute counts against PG `billing_pipeline_minute_stats`
    /// over `[start - skew, end + skew)` and probe `system.kafka_consumers` health.
    /// Returns `Ok(true)` if ready to run, `Ok(false)` to defer.
    async fn check_charges_completeness(
        &self,
        run_id: i64,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<bool, String> {
        let skew = ChronoDuration::seconds(self.cfg.skew_secs.max(0));
        let gate_start = floor_utc_minute(start - skew);
        let gate_end = ceil_utc_minute(end + skew);
        let pg_minutes = self.store.minute_usage_counts(gate_start, gate_end).await?;
        if pg_minutes.values().all(|&cnt| cnt <= 0) {
            return Ok(true);
        }

        let ch_minutes = self
            .fetch_ch_charge_minute_counts(gate_start, gate_end)
            .await?;
        let mut lagged_minutes = 0usize;
        let mut total_deficit = 0i64;
        for (&bucket_epoch, &pg_cnt) in &pg_minutes {
            if pg_cnt <= 0 {
                continue;
            }
            let ch_cnt = ch_minutes.get(&bucket_epoch).copied().unwrap_or(0);
            if ch_cnt < pg_cnt {
                lagged_minutes += 1;
                total_deficit = total_deficit.saturating_add(pg_cnt - ch_cnt);
            }
        }
        if lagged_minutes == 0 {
            return Ok(true);
        }

        let health = self.fetch_kafka_consumer_health().await?;
        let now = Utc::now();
        let now_epoch = u64::try_from(now.timestamp().max(0)).unwrap_or(0);
        let recent_exception = health.last_exception_epoch > 0
            && health
                .last_exception_epoch
                .saturating_add(u64::try_from(KAFKA_EXCEPTION_RECENT_SECS).unwrap_or(120))
                >= now_epoch;
        let consumer_unhealthy =
            health.consumer_rows == 0 || health.assigned_partitions == 0 || recent_exception;

        if consumer_unhealthy {
            warn!(
                run_id,
                lagged_minutes,
                total_deficit,
                consumer_rows = health.consumer_rows,
                assigned_partitions = health.assigned_partitions,
                last_exception_epoch = health.last_exception_epoch,
                "reconcile deferred: ClickHouse billing_charges_queue Kafka consumer unhealthy"
            );
            return Ok(false);
        }

        let elapsed_secs = {
            let mut map = self
                .deferred_since
                .lock()
                .map_err(|_| "deferred_since lock poisoned".to_string())?;
            let first = *map.entry(run_id).or_insert(now);
            (now - first).num_seconds().max(0)
        };
        if elapsed_secs < self.cfg.max_defer_secs {
            info!(
                run_id,
                lagged_minutes,
                total_deficit,
                elapsed_secs,
                max_defer_secs = self.cfg.max_defer_secs,
                "reconcile deferred: waiting for ClickHouse billing_charges to catch up"
            );
            return Ok(false);
        }

        warn!(
            run_id,
            lagged_minutes,
            total_deficit,
            elapsed_secs,
            "reconcile proceeding after max_defer_secs with healthy consumer; missing receipts will be self-healed"
        );
        Ok(true)
    }

    async fn run_window(
        &self,
        run_id: i64,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<RunOutcome, String> {
        let lower_bound = self
            .store
            .dedup_lower_bound(self.dedup_retention_days)
            .await?;
        self.ensure_window_in_dedup_retention(start, lower_bound)?;

        let Some(ready) = run_cancellable(
            shutdown,
            self.check_charges_completeness(run_id, start, end),
        )
        .await?
        else {
            return Ok(RunOutcome::Interrupted);
        };
        if !ready {
            return Ok(RunOutcome::Deferred);
        }

        let mut stats = RunStats::default();
        let span = ChronoDuration::seconds(
            self.cfg
                .chunk_secs
                .clamp(MIN_CHUNK_SECS, MAX_BUCKET_WINDOW_SECS),
        );
        let mut s = start;

        while s < end {
            let e = (s + span).min(end);
            for bucket_idx in 0..RECONCILE_HASH_BUCKETS {
                if *shutdown.borrow_and_update() {
                    return Ok(RunOutcome::Interrupted);
                }

                if run_cancellable(
                    shutdown,
                    self.reconcile_bucket(run_id, (s, e), bucket_idx, lower_bound, &mut stats),
                )
                .await?
                .is_none()
                {
                    return Ok(RunOutcome::Interrupted);
                }

                let more_work = bucket_idx + 1 < RECONCILE_HASH_BUCKETS || e < end;
                if more_work && self.cfg.chunk_pause_ms > 0 {
                    tokio::select! {
                        biased;
                        () = wait_shutdown(shutdown) => return Ok(RunOutcome::Interrupted),
                        () = tokio::time::sleep(Duration::from_millis(self.cfg.chunk_pause_ms)) => {}
                    }
                }
            }
            s = e;
        }
        Ok(RunOutcome::Completed(stats))
    }

    async fn ch_query_text(&self, sql: String) -> Result<String, String> {
        let resp = self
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
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!(
                "clickhouse {status}: {}",
                text.chars().take(300).collect::<String>()
            ));
        }
        Ok(text)
    }

    async fn ch_query<T: for<'de> Deserialize<'de>>(&self, sql: String) -> Result<Vec<T>, String> {
        let text = self.ch_query_text(sql).await?;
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

    async fn ch_query_reconcile_bucket(&self, sql: String) -> Result<BucketReconcileDiff, String> {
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
        let mut parser = BucketDiffStreamParser::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("clickhouse stream: {e}"))?
        {
            parser.feed_chunk(&chunk).await?;
        }
        parser.finish()
    }

    async fn fetch_ch_charge_minute_counts(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<HashMap<i64, i64>, String> {
        let charges_tbl =
            validate_clickhouse_charges_table_ident(&self.cfg.clickhouse_charges_table)?;
        let sql = format!(
            "SELECT toUnixTimestamp(toStartOfMinute(recorded_at)) AS bucket_epoch, count() AS cnt \
             FROM {charges_tbl} FINAL \
             WHERE recorded_at >= toDateTime64('{s}', 3, 'UTC') \
               AND recorded_at < toDateTime64('{e}', 3, 'UTC') \
             GROUP BY bucket_epoch \
             {CH_RECONCILE_SETTINGS} \
             FORMAT TabSeparated",
            s = ch_ts_ms(start),
            e = ch_ts_ms(end)
        );
        let text = self.ch_query_text(sql).await?;
        let mut out = HashMap::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split('\t');
            let epoch = parts
                .next()
                .ok_or_else(|| format!("malformed CH minute count line: {line}"))?
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("invalid CH bucket_epoch in '{line}': {e}"))?;
            let cnt = parts
                .next()
                .ok_or_else(|| format!("malformed CH minute count line: {line}"))?
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("invalid CH count in '{line}': {e}"))?;
            out.insert(epoch, cnt);
        }
        Ok(out)
    }

    async fn fetch_kafka_consumer_health(&self) -> Result<KafkaConsumerHealthRow, String> {
        let db = self.cfg.clickhouse_database();
        let sql = format!(
            "SELECT \
                 count() AS consumer_rows, \
                 sum(length(assignments.partition_id)) AS assigned_partitions, \
                 toUnixTimestamp(max(arrayMax(exceptions.time))) AS last_exception_epoch \
             FROM system.kafka_consumers \
             WHERE database = '{db}' AND table = 'billing_charges_queue' \
             FORMAT JSONEachRow"
        );
        let rows: Vec<KafkaConsumerHealthRow> = self.ch_query(sql).await?;
        Ok(rows.into_iter().next().unwrap_or(KafkaConsumerHealthRow {
            consumer_rows: 0,
            assigned_partitions: 0,
            last_exception_epoch: 0,
        }))
    }

    async fn fetch_reconcile_bucket(
        &self,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        bucket_idx: u8,
    ) -> Result<BucketReconcileDiff, String> {
        let req_tbl = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let chg_tbl = validate_clickhouse_charges_table_ident(&self.cfg.clickhouse_charges_table)?;
        let skew = ChronoDuration::seconds(self.cfg.skew_secs.max(0));
        let sql = build_reconcile_bucket_sql(req_tbl, chg_tbl, s, e, skew, bucket_idx);
        self.ch_query_reconcile_bucket(sql).await
    }

    async fn reconcile_bucket(
        &self,
        run_id: i64,
        (s, e): (DateTime<Utc>, DateTime<Utc>),
        bucket_idx: u8,
        lower_bound: DateTime<Utc>,
        stats: &mut RunStats,
    ) -> Result<(), String> {
        let diff = self.fetch_reconcile_bucket(s, e, bucket_idx).await?;
        stats.billable = stats.billable.saturating_add(diff.billable);
        if !diff.forward_diff.is_empty() {
            self.process_forward_diff(run_id, (s, e), lower_bound, diff.forward_diff, stats)
                .await?;
        }
        if !diff.reverse_diff.is_empty() {
            self.process_reverse_diff(run_id, (s, e), diff.reverse_diff, stats)
                .await?;
        }
        Ok(())
    }

    async fn process_forward_diff(
        &self,
        run_id: i64,
        (s, e): (DateTime<Utc>, DateTime<Utc>),
        lower_bound: DateTime<Utc>,
        diff_ids: HashSet<Uuid>,
        stats: &mut RunStats,
    ) -> Result<(), String> {
        // Partition diff IDs into valid UUIDv7 `(event_id, recorded_at)` vs invalid non-UUIDv7.
        let mut valid_candidates: Vec<(Uuid, DateTime<Utc>)> = Vec::with_capacity(diff_ids.len());
        for id in diff_ids {
            if let Some(rec_at) = deterministic_recorded_at(id) {
                valid_candidates.push((id, rec_at));
            } else {
                warn!(
                    run_id,
                    event_id = %id,
                    "reconcile: skipping non-UUIDv7 event_id from forward diff"
                );
                self.store
                    .record_anomaly(run_id, "invalid_event_id", id)
                    .await?;
            }
        }
        if valid_candidates.is_empty() {
            return Ok(());
        }
        valid_candidates.sort_by_key(|(id, _)| *id);

        // Step 1: CH exact recheck over [min_ts, max_ts] to eliminate slow requests (> skew_secs).
        let ch_exact_found = self.recheck_charges_exact(&valid_candidates).await?;
        let remaining: Vec<(Uuid, DateTime<Utc>)> = valid_candidates
            .into_iter()
            .filter(|(id, _)| !ch_exact_found.contains(id))
            .collect();
        if remaining.is_empty() {
            return Ok(());
        }

        // Step 2: PG `billing_event_dedup` PK lookup -> heal missing CH receipts (never re-debit).
        let batch_size = self
            .cfg
            .pg_batch_size
            .clamp(MIN_PG_BATCH_SIZE, MAX_PG_BATCH_SIZE);
        let mut found_in_pg: HashMap<Uuid, DedupRecord> = HashMap::new();
        for batch in remaining.chunks(batch_size) {
            let batch_ids: Vec<Uuid> = batch.iter().map(|(id, _)| *id).collect();
            let (min_ts, max_ts) = pair_recorded_at_bounds(batch);
            for rec in self
                .store
                .find_dedup_records_in_range(&batch_ids, min_ts, max_ts)
                .await?
            {
                found_in_pg.insert(rec.event_id, rec);
            }
        }

        if !found_in_pg.is_empty() {
            let heal_records: Vec<DedupRecord> = found_in_pg.values().cloned().collect();
            let healed = self.heal_missing_ch_receipts(s, e, &heal_records).await?;
            stats.healed = stats
                .healed
                .saturating_add(i64::try_from(healed).unwrap_or(0));
        }

        let missing_candidates: Vec<(Uuid, DateTime<Utc>)> = remaining
            .into_iter()
            .filter(|(id, _)| !found_in_pg.contains_key(id))
            .collect();
        if missing_candidates.is_empty() {
            return Ok(());
        }

        // Step 3: PG `usage_outbox` statuses & orphan processed reset.
        let to_reenqueue = self
            .classify_missing_outbox_candidates(
                run_id,
                &missing_candidates,
                batch_size,
                lower_bound,
                stats,
            )
            .await?;

        // Step 4: True missing backfill to `usage_outbox`.
        if !to_reenqueue.is_empty() {
            let ids: Vec<Uuid> = to_reenqueue.into_iter().map(|(id, _)| id).collect();
            self.reenqueue_missing_from_clickhouse(s, e, &ids, lower_bound, stats)
                .await?;
        }
        Ok(())
    }

    async fn classify_missing_outbox_candidates(
        &self,
        run_id: i64,
        missing_candidates: &[(Uuid, DateTime<Utc>)],
        batch_size: usize,
        lower_bound: DateTime<Utc>,
        stats: &mut RunStats,
    ) -> Result<Vec<(Uuid, DateTime<Utc>)>, String> {
        let mut outbox_info: HashMap<Uuid, (String, Uuid)> = HashMap::new();
        for batch in missing_candidates.chunks(batch_size) {
            let batch_ids: Vec<Uuid> = batch.iter().map(|(id, _)| *id).collect();
            for (event_id, status, tenant_id) in self.store.find_outbox_statuses(&batch_ids).await?
            {
                outbox_info.insert(event_id, (status, tenant_id));
            }
        }

        let mut to_reenqueue: Vec<(Uuid, DateTime<Utc>)> = Vec::new();
        for &(event_id, rec_at) in missing_candidates {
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
                        .record_anomaly(run_id, "outbox_dead_letter", event_id)
                        .await?;
                }
                ForwardDisposition::OutboxOrphanProcessed => {
                    if rec_at < lower_bound {
                        return Err(format!(
                            "reconcile fail-closed: orphan outbox event {event_id} recorded_at {rec_at} < dedup lower_bound {lower_bound}"
                        ));
                    }
                    stats.missing += 1;
                    warn!(
                        %event_id,
                        tenant_id = ?tenant_id,
                        "reconcile: orphan processed usage_outbox row without billing_event_dedup; resetting to pending"
                    );
                    self.store
                        .record_anomaly(run_id, "outbox_orphan_processed", event_id)
                        .await?;
                    let n = self
                        .store
                        .reset_orphan_processed_outbox(event_id, rec_at)
                        .await?;
                    stats.reenqueued += i64::try_from(n).unwrap_or(0);
                }
                ForwardDisposition::MissingReenqueue => {
                    if rec_at < lower_bound {
                        return Err(format!(
                            "reconcile fail-closed: missing event {event_id} recorded_at {rec_at} < dedup lower_bound {lower_bound}"
                        ));
                    }
                    to_reenqueue.push((event_id, rec_at));
                }
            }
        }
        Ok(to_reenqueue)
    }

    async fn recheck_charges_exact(
        &self,
        candidates: &[(Uuid, DateTime<Utc>)],
    ) -> Result<HashSet<Uuid>, String> {
        let chg_tbl = validate_clickhouse_charges_table_ident(&self.cfg.clickhouse_charges_table)?;
        let mut found = HashSet::new();
        for chunk in candidates.chunks(500) {
            let (min_ts, max_ts) = pair_recorded_at_bounds(chunk);
            let ids: Vec<Uuid> = chunk.iter().map(|(id, _)| *id).collect();
            let id_list = format_uuid_in_list(&ids);
            let sql = format!(
                "SELECT event_id \
                 FROM {chg_tbl} \
                 WHERE recorded_at >= toDateTime64('{min_s}', 3, 'UTC') \
                   AND recorded_at <= toDateTime64('{max_s}', 3, 'UTC') \
                   AND event_id IN ({id_list}) \
                 {CH_RECONCILE_SETTINGS} \
                 FORMAT TabSeparated",
                min_s = ch_ts_ms(min_ts),
                max_s = ch_ts_ms(max_ts),
            );
            found.extend(self.ch_query_event_ids(sql).await?);
        }
        Ok(found)
    }

    async fn heal_missing_ch_receipts(
        &self,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        dedup_records: &[DedupRecord],
    ) -> Result<usize, String> {
        let Some(ref publisher) = self.heal_publisher else {
            warn!(
                count = dedup_records.len(),
                "reconcile found PG-charged events missing from CH billing_charges, but no heal publisher configured"
            );
            return Ok(0);
        };
        let req_tbl = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let s_str = ch_ts(s);
        let e_str = ch_ts(e);
        let mut meta_by_event: HashMap<Uuid, (String, String)> = HashMap::new();

        for chunk in dedup_records.chunks(500) {
            let ids: Vec<Uuid> = chunk.iter().map(|r| r.event_id).collect();
            let id_list = format_uuid_in_list(&ids);
            let sql = format!(
                "SELECT event_id, \
                        argMax(request_id, attempt_order) AS request_id, \
                        argMax(product_id, attempt_order) AS product_id \
                 FROM {req_tbl} FINAL \
                 WHERE service = 'mazbri-gateway' \
                   AND billable = 1 \
                   AND timestamp >= toDateTime64('{s_str}', 9, 'UTC') \
                   AND timestamp < toDateTime64('{e_str}', 9, 'UTC') \
                   AND event_id IN ({id_list}) \
                 GROUP BY event_id \
                 {CH_RECONCILE_SETTINGS} \
                 FORMAT JSONEachRow"
            );
            let rows: Vec<HealMetaRow> = self.ch_query(sql).await?;
            for row in rows {
                if let Ok(ev) = Uuid::parse_str(&row.event) {
                    meta_by_event.insert(ev, (row.request, row.product));
                }
            }
        }

        let mut receipts = Vec::with_capacity(dedup_records.len());
        for rec in dedup_records {
            let (request_id, product_id) = meta_by_event
                .get(&rec.event_id)
                .cloned()
                .unwrap_or_else(|| (String::new(), String::new()));
            receipts.push(ChargeReceipt::heal(
                rec.recorded_at,
                rec.event_id,
                request_id,
                rec.tenant_id,
                Some(product_id.as_str()),
                1,
                rec.billable_amount,
            ));
        }

        let healed_count = publisher.publish_heal(receipts).await?;
        warn!(
            healed = healed_count,
            "reconcile: self-healed missing ClickHouse billing_charges receipts from PG billing_event_dedup"
        );
        Ok(healed_count)
    }

    async fn reenqueue_missing_from_clickhouse(
        &self,
        s: DateTime<Utc>,
        e: DateTime<Utc>,
        missing_ids: &[Uuid],
        lower_bound: DateTime<Utc>,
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
                        price, billing_code, served_by \
                 FROM {table} FINAL \
                 WHERE service = 'mazbri-gateway' \
                   AND billable = 1 \
                   AND event_id != '' \
                   AND timestamp >= toDateTime64('{s_str}', 9, 'UTC') \
                   AND timestamp < toDateTime64('{e_str}', 9, 'UTC') \
                   AND event_id IN ({id_list}) \
                 {CH_RECONCILE_SETTINGS} \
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
                let Some(rec_at) = deterministic_recorded_at(event.event_id) else {
                    return Err(format!(
                        "reconcile fail-closed: rebuilt event {} is not UUIDv7",
                        event.event_id
                    ));
                };
                if rec_at < lower_bound {
                    return Err(format!(
                        "reconcile fail-closed: rebuilt event {} recorded_at {rec_at} < dedup lower_bound {lower_bound}",
                        event.event_id
                    ));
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

    async fn process_reverse_diff(
        &self,
        run_id: i64,
        (s, e): (DateTime<Utc>, DateTime<Utc>),
        candidates: HashSet<Uuid>,
        stats: &mut RunStats,
    ) -> Result<(), String> {
        let req_tbl = validate_clickhouse_table_ident(&self.cfg.clickhouse_table)?;
        let skew = ChronoDuration::seconds(self.cfg.skew_secs.max(0));
        let mut unmatched: Vec<Uuid> = candidates.into_iter().collect();
        unmatched.sort_unstable();

        // 72-hour wide window recheck (without `billable` filter) before flagging anomaly.
        let mut seen_wide: HashSet<Uuid> = HashSet::new();
        let wide_start = ch_ts(s - ChronoDuration::hours(72));
        let wide_end = ch_ts((e + skew).max(Utc::now()));
        for chunk in unmatched.chunks(200) {
            let id_list = format_uuid_in_list(chunk);
            let wide_sql = format!(
                "SELECT event_id \
                 FROM {req_tbl} \
                 WHERE service = 'mazbri-gateway' \
                   AND event_id != '' \
                   AND timestamp >= toDateTime64('{wide_start}', 9, 'UTC') \
                   AND timestamp < toDateTime64('{wide_end}', 9, 'UTC') \
                   AND event_id IN ({id_list}) \
                 {CH_RECONCILE_SETTINGS} \
                 FORMAT TabSeparated"
            );
            seen_wide.extend(self.ch_query_event_ids(wide_sql).await?);
        }

        for event_id in unmatched {
            if seen_wide.contains(&event_id) {
                continue;
            }
            stats.reverse += 1;
            self.store
                .record_anomaly(run_id, "missing_in_access_log", event_id)
                .await?;
        }
        Ok(())
    }
}

fn build_reconcile_bucket_sql(
    req_tbl: &str,
    chg_tbl: &str,
    s: DateTime<Utc>,
    e: DateTime<Utc>,
    skew: ChronoDuration,
    bucket_idx: u8,
) -> String {
    let s_str = ch_ts(s);
    let e_str = ch_ts(e);
    let s_skew = ch_ts(s - skew);
    let e_skew = ch_ts(e + skew);
    let s_ms = ch_ts_ms(s);
    let e_ms = ch_ts_ms(e);
    let s_skew_ms = ch_ts_ms(s - skew);
    let e_skew_ms = ch_ts_ms(e + skew);
    format!(
        "SELECT \
             item.1 AS kind, \
             item.2 AS payload \
         FROM ( \
             SELECT arrayJoin(arrayConcat( \
                 [('C', toString(countIf(bitAnd(m, 1) != 0)))], \
                 groupArrayIf( \
                     ('F', if(isNotNull(u), toString(u), bad_id)), \
                     bitAnd(m, 1) != 0 AND bitAnd(m, 8) = 0 \
                 ), \
                 groupArrayIf( \
                     ('R', if(isNotNull(u), toString(u), bad_id)), \
                     bitAnd(m, 4) != 0 AND bitAnd(m, 2) = 0 \
                 ) \
             )) AS item \
             FROM ( \
                 SELECT \
                     toUUIDOrNull(event_id) AS u, \
                     if(isNull(u), event_id, '') AS bad_id, \
                     groupBitOr(mask) AS m \
                 FROM ( \
                     SELECT \
                         event_id, \
                         toUInt8(if( \
                             timestamp >= toDateTime64('{s_str}', 9, 'UTC') \
                             AND timestamp < toDateTime64('{e_str}', 9, 'UTC') \
                             AND billable = 1, \
                             3, 2 \
                         )) AS mask \
                     FROM {req_tbl} \
                     WHERE service = 'mazbri-gateway' \
                       AND timestamp >= toDateTime64('{s_skew}', 9, 'UTC') \
                       AND timestamp < toDateTime64('{e_skew}', 9, 'UTC') \
                       AND event_id != '' \
                       AND bitAnd(cityHash64(event_id), {RECONCILE_HASH_BUCKET_MASK}) = {bucket_idx} \
                     UNION ALL \
                     SELECT \
                         event_id, \
                         toUInt8(if( \
                             recorded_at >= toDateTime64('{s_ms}', 3, 'UTC') \
                             AND recorded_at < toDateTime64('{e_ms}', 3, 'UTC'), \
                             12, 8 \
                         )) AS mask \
                     FROM {chg_tbl} \
                     WHERE recorded_at >= toDateTime64('{s_skew_ms}', 3, 'UTC') \
                       AND recorded_at < toDateTime64('{e_skew_ms}', 3, 'UTC') \
                       AND bitAnd(cityHash64(event_id), {RECONCILE_HASH_BUCKET_MASK}) = {bucket_idx} \
                 ) \
                 GROUP BY u, bad_id \
             ) \
         ) \
         {CH_RECONCILE_BUCKET_SETTINGS} \
         FORMAT TabSeparated"
    )
}

fn pair_recorded_at_bounds(pairs: &[(Uuid, DateTime<Utc>)]) -> (DateTime<Utc>, DateTime<Utc>) {
    let mut iter = pairs.iter().map(|(_, ts)| *ts);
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

fn ts(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).single().unwrap_or_else(Utc::now)
}

fn ch_ts(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

fn ch_ts_ms(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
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
        served_by: ServedBy::parse_lossy(&r.served_by),
        saved_upstream_cost: Decimal::ZERO,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charge_publisher::ChargeReceiptSource;
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;

    fn uuid_v7_at(ts: DateTime<Utc>) -> Uuid {
        let secs = u64::try_from(ts.timestamp().max(0)).unwrap_or(0);
        let subsec_nanos = ts.timestamp_subsec_nanos();
        let ctx = uuid::ContextV7::new();
        Uuid::new_v7(uuid::Timestamp::from_unix(&ctx, secs, subsec_nanos))
    }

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
        dedup_records: Vec<DedupRecord>,
        outbox: HashMap<Uuid, (String, Uuid)>,
        anomalies: HashSet<(String, Uuid)>,
        enqueued_events: Vec<UsageOutboxEvent>,
        runs: Vec<MockRun>,
        minute_counts: HashMap<i64, i64>,
        lower_bound_override: Option<DateTime<Utc>>,
    }

    #[derive(Default)]
    struct InMemoryStore {
        state: Mutex<InMemoryState>,
    }

    #[derive(Default)]
    struct MockHealPublisher {
        healed: Mutex<Vec<ChargeReceipt>>,
    }

    #[async_trait]
    impl ChargeHealPublisher for MockHealPublisher {
        async fn publish_heal(&self, receipts: Vec<ChargeReceipt>) -> Result<usize, String> {
            let n = receipts.len();
            self.healed.lock().expect("lock").extend(receipts);
            Ok(n)
        }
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

        async fn dedup_lower_bound(&self, retention_days: i32) -> Result<DateTime<Utc>, String> {
            let st = self.state.lock().expect("lock");
            if let Some(lb) = st.lower_bound_override {
                return Ok(lb);
            }
            Ok(crate::rollup::dedup_retention_lower_bound(
                Utc::now(),
                retention_days,
            ))
        }

        async fn find_dedup_records_in_range(
            &self,
            ids: &[Uuid],
            min_ts: DateTime<Utc>,
            max_ts: DateTime<Utc>,
        ) -> Result<Vec<DedupRecord>, String> {
            let st = self.state.lock().expect("lock");
            let want: HashSet<Uuid> = ids.iter().copied().collect();
            Ok(st
                .dedup_records
                .iter()
                .filter(|r| {
                    r.recorded_at >= min_ts && r.recorded_at <= max_ts && want.contains(&r.event_id)
                })
                .cloned()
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
                .dedup_records
                .iter()
                .any(|r| r.event_id == event_id && r.recorded_at == recorded_at);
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

        async fn minute_usage_counts(
            &self,
            start: DateTime<Utc>,
            end: DateTime<Utc>,
        ) -> Result<HashMap<i64, i64>, String> {
            let st = self.state.lock().expect("lock");
            Ok(st
                .minute_counts
                .iter()
                .filter(|&(&epoch, _)| epoch >= start.timestamp() && epoch < end.timestamp())
                .map(|(&k, &v)| (k, v))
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
            "billing_code": 1,
            "served_by": "cbpro_vault"
        })
        .to_string()
    }

    #[test]
    fn due_window_only_when_closed_and_enforces_max_catchup() {
        let now = 100 * 3600 + 15 * 60;
        assert_eq!(
            next_due_window(None, now, 3600, 600, 86_400).expect("ok"),
            Some((99 * 3600, 100 * 3600))
        );
        assert_eq!(
            next_due_window(Some(100 * 3600), now, 3600, 600, 86_400).expect("ok"),
            None
        );
        assert_eq!(
            next_due_window(Some(98 * 3600), now, 3600, 600, 86_400).expect("ok"),
            Some((98 * 3600, 99 * 3600))
        );
        // Watermark older than max_catchup_secs fails closed.
        let stale_watermark = now - 86_400 - 1;
        assert!(next_due_window(Some(stale_watermark), now, 3600, 600, 86_400).is_err());
    }

    #[test]
    fn table_whitelists_reject_cross_swap_and_injection() {
        assert!(validate_clickhouse_table_ident("mazbri_logs.request_logs").is_ok());
        assert!(validate_clickhouse_charges_table_ident("mazbri_logs.billing_charges").is_ok());
        // Cross-swapping tables must fail.
        assert!(validate_clickhouse_table_ident("mazbri_logs.billing_charges").is_err());
        assert!(validate_clickhouse_charges_table_ident("mazbri_logs.request_logs").is_err());
        // Mismatched schemas in config must fail.
        let mismatched = ReconcileConfig {
            clickhouse_table: "db_a.request_logs".into(),
            clickhouse_charges_table: "db_b.billing_charges".into(),
            ..ReconcileConfig::default()
        };
        assert!(mismatched.validate().is_err());

        for bad in [
            "",
            "system.request_logs",
            "system.billing_charges",
            "mazbri_logs.request_logs; DROP TABLE x",
        ] {
            assert!(validate_clickhouse_table_ident(bad).is_err());
            assert!(validate_clickhouse_charges_table_ident(bad).is_err());
        }
    }

    #[test]
    fn reconcile_sql_invariants_point_to_billing_event_dedup() {
        assert!(FORWARD_DEDUP_PRUNED_SQL.contains("FROM billing_event_dedup"));
        assert!(RESET_ORPHAN_PROCESSED_OUTBOX_SQL.contains("retry_count = 0"));
        assert!(RESET_ORPHAN_PROCESSED_OUTBOX_SQL.contains(
            "NOT EXISTS (SELECT 1 FROM billing_event_dedup WHERE event_id = $1 AND recorded_at = $2)"
        ));
    }

    #[tokio::test]
    async fn forward_heals_pg_dedup_eliminates_slow_ch_and_backfills_missing() {
        let now = Utc::now();
        let s = now - ChronoDuration::minutes(10);
        let e = now - ChronoDuration::minutes(5);
        let lower_bound = crate::rollup::dedup_retention_lower_bound(now, 3);
        let tenant_id = Uuid::now_v7();

        let slow_in_ch = uuid_v7_at(s - ChronoDuration::minutes(20));
        let missing_receipt_in_pg = uuid_v7_at(s + ChronoDuration::seconds(30));
        let orphan_processed = uuid_v7_at(s + ChronoDuration::seconds(60));
        let truly_missing = uuid_v7_at(s + ChronoDuration::seconds(90));
        let non_v7_uuid = Uuid::new_v4();

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            st.lower_bound_override = Some(lower_bound);
            st.dedup_records.push(DedupRecord {
                event_id: missing_receipt_in_pg,
                tenant_id,
                recorded_at: deterministic_recorded_at(missing_receipt_in_pg).expect("v7"),
                billable_amount: Decimal::from_str("0.015000").expect("dec"),
            });
            st.outbox
                .insert(orphan_processed, ("processed".into(), tenant_id));
        }

        let heal_pub = Arc::new(MockHealPublisher::default());
        let (ch_url, srv) = spawn_mock_ch(move |sql| async move {
            if sql.contains("groupBitOr(mask)") {
                assert!(!sql.contains(" FINAL "));
                assert!(sql.contains("max_bytes_before_external_group_by = 157286400"));
                (
                    StatusCode::OK,
                    Body::from(format!(
                        "C\t10\nF\t{slow_in_ch}\nF\t{missing_receipt_in_pg}\nF\t{orphan_processed}\nF\t{truly_missing}\nF\t{non_v7_uuid}\n"
                    )),
                )
            } else if sql.contains("FROM mazbri_logs.billing_charges WHERE")
                && sql.contains("event_id IN")
            {
                // Exact CH recheck (without FINAL) finds `slow_in_ch`.
                (StatusCode::OK, Body::from(format!("{slow_in_ch}\n")))
            } else if sql.contains("argMax(request_id, attempt_order)") {
                assert!(sql.contains("FROM mazbri_logs.request_logs FINAL"));
                let meta = serde_json::json!({
                    "event_id": missing_receipt_in_pg.to_string(),
                    "request_id": "req-heal-1",
                    "product_id": "8000000001"
                })
                .to_string();
                (StatusCode::OK, Body::from(format!("{meta}\n")))
            } else if sql.contains("intDiv(duration_us, 1000)") {
                assert!(sql.contains("FROM mazbri_logs.request_logs FINAL"));
                let row = access_row_json(truly_missing, tenant_id);
                (StatusCode::OK, Body::from(format!("{row}\n")))
            } else {
                (StatusCode::OK, Body::empty())
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            chunk_pause_ms: 0,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone())
            .expect("job")
            .with_heal_publisher(heal_pub.clone());

        let mut stats = RunStats::default();
        job.reconcile_bucket(1, (s, e), 0, lower_bound, &mut stats)
            .await
            .expect("reconcile_bucket ok");

        assert_eq!(stats.billable, 10);
        assert_eq!(stats.healed, 1);
        assert_eq!(stats.missing, 2); // orphan_processed + truly_missing
        assert_eq!(stats.reenqueued, 2);

        let healed = heal_pub.healed.lock().expect("lock");
        assert_eq!(healed.len(), 1);
        assert_eq!(healed[0].event_id, missing_receipt_in_pg);
        assert_eq!(healed[0].source, ChargeReceiptSource::Heal);
        assert_eq!(healed[0].version >> 48, 1);
        assert_eq!(healed[0].request_id, "req-heal-1");
        assert_eq!(healed[0].billable_units, 1);

        let st = store.state.lock().expect("lock");
        assert_eq!(st.enqueued_events.len(), 1);
        assert_eq!(st.enqueued_events[0].event_id, truly_missing);
        assert_eq!(st.enqueued_events[0].served_by, ServedBy::CbproVault);
        assert_eq!(st.enqueued_events[0].saved_upstream_cost, Decimal::ZERO);
        assert_eq!(
            st.outbox.get(&orphan_processed).map(|(s, _)| s.as_str()),
            Some("pending")
        );
        assert!(
            st.anomalies
                .contains(&("invalid_event_id".into(), non_v7_uuid))
        );
        srv.abort();
    }

    #[tokio::test]
    async fn retention_lower_bound_guard_fails_closed_for_window_and_boundary_event() {
        let now = Utc::now();
        let lower_bound = crate::rollup::dedup_retention_lower_bound(now, 3);
        let store = Arc::new(InMemoryStore::default());
        store.state.lock().expect("lock").lower_bound_override = Some(lower_bound);

        let (ch_url, srv) = spawn_mock_ch(|_| async { (StatusCode::OK, Body::empty()) }).await;
        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            skew_secs: 300,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone()).expect("job");

        // Window starting right at lower_bound fails because `window_start - skew_secs < lower_bound`.
        let (_tx, mut rx) = watch::channel(false);
        let err = job
            .run_window(
                1,
                lower_bound + ChronoDuration::seconds(100),
                lower_bound + ChronoDuration::hours(1),
                &mut rx,
            )
            .await
            .expect_err("must fail closed");
        assert!(err.contains("fail-closed"));
        assert!(store.state.lock().expect("lock").enqueued_events.is_empty());
        srv.abort();
    }

    #[tokio::test]
    async fn completeness_gate_defers_when_unhealthy_and_proceeds_after_max_defer_when_healthy() {
        let now = Utc::now();
        let s = floor_utc_minute(now - ChronoDuration::minutes(20));
        let e = s + ChronoDuration::minutes(5);
        let lower_bound = crate::rollup::dedup_retention_lower_bound(now, 3);

        let store = Arc::new(InMemoryStore::default());
        {
            let mut st = store.state.lock().expect("lock");
            st.lower_bound_override = Some(lower_bound);
            st.minute_counts.insert(s.timestamp(), 50);
        }

        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let healthy_srv = Arc::clone(&healthy);
        let (ch_url, srv) = spawn_mock_ch(move |sql| {
            let healthy_srv = Arc::clone(&healthy_srv);
            async move {
                if sql.contains("toStartOfMinute(recorded_at)") {
                    (
                        StatusCode::OK,
                        Body::from(format!("{}\t10\n", s.timestamp())),
                    )
                } else if sql.contains("system.kafka_consumers") {
                    let assigned = if healthy_srv.load(std::sync::atomic::Ordering::Acquire) {
                        6
                    } else {
                        0
                    };
                    let row = serde_json::json!({
                        "consumer_rows": "4",
                        "assigned_partitions": assigned.to_string(),
                        "last_exception_epoch": "0"
                    })
                    .to_string();
                    (StatusCode::OK, Body::from(format!("{row}\n")))
                } else {
                    (StatusCode::OK, Body::from("0\n"))
                }
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            max_defer_secs: 60,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store).expect("job");

        // Unhealthy consumer (assigned_partitions = 0) -> deferred.
        assert!(!job.check_charges_completeness(9, s, e).await.expect("ok"));

        // Healthy consumer -> first time deferred.
        healthy.store(true, std::sync::atomic::Ordering::Release);
        assert!(!job.check_charges_completeness(9, s, e).await.expect("ok"));

        // Backdate first_deferred_at past max_defer_secs -> proceeds!
        job.deferred_since
            .lock()
            .expect("lock")
            .insert(9, Utc::now() - ChronoDuration::seconds(120));
        assert!(job.check_charges_completeness(9, s, e).await.expect("ok"));
        srv.abort();
    }

    #[tokio::test]
    async fn reverse_diff_runs_even_when_bucket_billable_count_is_zero_and_skips_final_in_wide_recheck()
     {
        let now = Utc::now();
        let s = now - ChronoDuration::minutes(10);
        let e = now - ChronoDuration::minutes(5);
        let lower_bound = crate::rollup::dedup_retention_lower_bound(now, 3);
        let in_wide = Uuid::now_v7();
        let truly_missing = Uuid::now_v7();

        let store = Arc::new(InMemoryStore::default());
        let (ch_url, srv) = spawn_mock_ch(move |sql| async move {
            if sql.contains("groupBitOr(mask)") {
                (
                    StatusCode::OK,
                    Body::from(format!("C\t0\nR\t{in_wide}\nR\t{truly_missing}\n")),
                )
            } else if sql.contains("event_id IN") {
                assert!(!sql.contains(" FINAL "));
                (StatusCode::OK, Body::from(format!("{in_wide}\n")))
            } else {
                (StatusCode::OK, Body::empty())
            }
        })
        .await;

        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg, store.clone()).expect("job");

        let mut stats = RunStats::default();
        job.reconcile_bucket(1, (s, e), 0, lower_bound, &mut stats)
            .await
            .expect("reconcile_bucket ok");
        assert_eq!(stats.billable, 0);
        assert_eq!(stats.reverse, 1);
        let st = store.state.lock().expect("lock");
        assert!(
            st.anomalies
                .contains(&("missing_in_access_log".into(), truly_missing))
        );
        assert!(
            !st.anomalies
                .contains(&("missing_in_access_log".into(), in_wide))
        );
        srv.abort();
    }

    #[tokio::test]
    async fn run_window_aggregates_four_buckets_and_fails_closed_on_non_uuid_bad_id() {
        let now = Utc::now();
        let s = floor_utc_minute(now - ChronoDuration::hours(2));
        let e = s + ChronoDuration::hours(1);
        let lower_bound = crate::rollup::dedup_retention_lower_bound(now, 3);

        let seen_buckets = Arc::new(Mutex::new(Vec::<u8>::new()));
        let seen_buckets_srv = Arc::clone(&seen_buckets);
        let (ch_url, srv) = spawn_mock_ch(move |sql| {
            let seen_buckets_srv = Arc::clone(&seen_buckets_srv);
            async move {
                if sql.contains("groupBitOr(mask)") {
                    for idx in 0..RECONCILE_HASH_BUCKETS {
                        if sql.contains(&format!(
                            "bitAnd(cityHash64(event_id), {RECONCILE_HASH_BUCKET_MASK}) = {idx}"
                        )) {
                            seen_buckets_srv.lock().expect("lock").push(idx);
                            let cnt = i64::from(idx) + 1;
                            return (StatusCode::OK, Body::from(format!("C\t{cnt}\n")));
                        }
                    }
                    return (StatusCode::BAD_REQUEST, Body::from("missing bucket filter"));
                }
                (StatusCode::OK, Body::empty())
            }
        })
        .await;

        let store = Arc::new(InMemoryStore::default());
        store.state.lock().expect("lock").lower_bound_override = Some(lower_bound);
        let cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: ch_url,
            chunk_secs: 3600,
            chunk_pause_ms: 0,
            ..ReconcileConfig::default()
        };
        let job = ReconcileJob::with_store(cfg.clone(), store.clone()).expect("job");
        let (_tx, mut rx) = watch::channel(false);
        let outcome = job.run_window(7, s, e, &mut rx).await.expect("run_window");
        match outcome {
            RunOutcome::Completed(stats) => assert_eq!(stats.billable, 1 + 2 + 3 + 4),
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(*seen_buckets.lock().expect("lock"), vec![0, 1, 2, 3]);

        // Smaller chunk_secs slices the 1h window into multiple chunks.
        seen_buckets.lock().expect("lock").clear();
        let half_hour_job = ReconcileJob::with_store(
            ReconcileConfig {
                chunk_secs: 1800,
                ..cfg
            },
            store.clone(),
        )
        .expect("half_hour_job");
        let outcome2 = half_hour_job
            .run_window(8, s, e, &mut rx)
            .await
            .expect("run_window 2 chunks");
        match outcome2 {
            RunOutcome::Completed(stats) => assert_eq!(stats.billable, (1 + 2 + 3 + 4) * 2),
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(
            *seen_buckets.lock().expect("lock"),
            vec![0, 1, 2, 3, 0, 1, 2, 3]
        );
        srv.abort();

        // Non-UUID bad_id returned from CH must fail closed.
        let (bad_url, bad_srv) = spawn_mock_ch(|sql| async move {
            if sql.contains("groupBitOr(mask)") {
                (StatusCode::OK, Body::from("C\t1\nF\tnot-a-valid-uuid\n"))
            } else {
                (StatusCode::OK, Body::empty())
            }
        })
        .await;
        let bad_cfg = ReconcileConfig {
            enabled: true,
            clickhouse_url: bad_url,
            chunk_pause_ms: 0,
            ..ReconcileConfig::default()
        };
        let bad_job = ReconcileJob::with_store(bad_cfg, store).expect("job");
        let mut stats = RunStats::default();
        let err = bad_job
            .reconcile_bucket(8, (s, e), 0, lower_bound, &mut stats)
            .await
            .expect_err("dirty event_id must fail closed");
        assert!(err.contains("invalid forward event_id"));
        bad_srv.abort();
    }
}
