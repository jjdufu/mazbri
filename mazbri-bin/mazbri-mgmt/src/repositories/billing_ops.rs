//! 计费链路运维只读查询：所有计数都以 `created_at` 时间窗过滤（走 `idx_*_created_at`），
//! 不做全表扫描。

use chrono::{DateTime, Utc};
use mazbri_billing::rollup::ensure_usage_records_in_retention;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::PgPool;

/// 漏斗分层计数查询结果（含长窗首残差因超期跳过标记）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FunnelCounts {
    pub usage_count: i64,
    pub ledger_count: i64,
    pub residual_unavailable: bool,
}

/// 漏斗分层查询错误：区分保留期超界与底层数据库故障。
#[derive(Debug)]
pub enum FunnelQueryError {
    RetentionExceeded(String),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for FunnelQueryError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct StatusCount {
    pub status: String,
    pub count: i64,
}

/// 明细分页（limit 已收敛到 1–200）。
#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ChargeFailureRow {
    pub id: i64,
    pub queue_id: uuid::Uuid,
    pub tenant_id: uuid::Uuid,
    pub amount: Decimal,
    pub error_message: String,
    pub attempt_number: i32,
    pub queue_status: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DeadLetterRow {
    pub source: String,
    pub id: String,
    pub tenant_id: uuid::Uuid,
    pub retry_count: i32,
    pub error_message: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn outbox_by_status(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Vec<StatusCount>, sqlx::Error> {
    sqlx::query_as::<_, StatusCount>(
        "SELECT status::text AS status, count(*) AS count FROM usage_outbox \
         WHERE created_at >= $1 GROUP BY status ORDER BY status",
    )
    .bind(since)
    .fetch_all(pool)
    .await
}

async fn funnel_short_medium_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<FunnelCounts, FunnelQueryError> {
    let full_min_start = mazbri_billing::rollup::ceil_utc_minute(since);
    let (mut usage_cnt, mut ledger_cnt): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(usage_count), 0)::bigint, \
                COALESCE(SUM(ledger_charge_count), 0)::bigint \
         FROM billing_pipeline_minute_stats \
         WHERE bucket_1m >= $1",
    )
    .bind(full_min_start)
    .fetch_one(&mut **tx)
    .await?;
    let mut residual_unavailable = false;
    if since < full_min_start {
        if ensure_usage_records_in_retention(since, now, retention_days, "计费漏斗首分钟残差")
            .is_ok()
        {
            let head_usage: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM usage_records WHERE recorded_at >= $1 AND recorded_at < $2",
            )
            .bind(since)
            .bind(full_min_start)
            .fetch_one(&mut **tx)
            .await?;
            usage_cnt += head_usage;
        } else {
            residual_unavailable = true;
        }
        let head_ledger: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(item_count), 0)::bigint \
             FROM ledger_entries \
             WHERE entry_type = 'CHARGE' AND created_at >= $1 AND created_at < $2",
        )
        .bind(since)
        .bind(full_min_start)
        .fetch_one(&mut **tx)
        .await?;
        ledger_cnt += head_ledger;
    }
    Ok(FunnelCounts {
        usage_count: usage_cnt,
        ledger_count: ledger_cnt,
        residual_unavailable,
    })
}

async fn funnel_long_range_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    min_wm: Option<DateTime<Utc>>,
    retention_days: i32,
) -> Result<FunnelCounts, FunnelQueryError> {
    let mid_hour = mazbri_billing::rollup::floor_utc_hour(now - chrono::Duration::hours(24));
    let h_start = mazbri_billing::rollup::ceil_utc_hour(since);
    let mut usage_cnt = 0i64;
    let mut residual_unavailable = false;
    if since < h_start {
        if ensure_usage_records_in_retention(since, now, retention_days, "计费漏斗长窗首残差")
            .is_ok()
        {
            let head_usage: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM usage_records WHERE recorded_at >= $1 AND recorded_at < $2",
            )
            .bind(since)
            .bind(h_start)
            .fetch_one(&mut **tx)
            .await?;
            usage_cnt += head_usage;
        } else {
            residual_unavailable = true;
        }
    }
    if h_start < mid_hour {
        let hourly_usage: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(usage_total_count), 0)::bigint \
             FROM ( \
                 SELECT usage_total_count FROM usage_hourly_rollup \
                 WHERE bucket_hour >= $1 AND bucket_hour < $2 \
                 UNION ALL \
                 SELECT usage_total_count FROM usage_rollup_delta \
                 WHERE bucket_hour >= $1 AND bucket_hour < $2 \
             ) combined",
        )
        .bind(h_start)
        .bind(mid_hour)
        .fetch_one(&mut **tx)
        .await?;
        usage_cnt += hourly_usage;
    }
    let recent_start = h_start.max(mid_hour);
    let tail_usage: i64 = if min_wm.is_some_and(|w| recent_start >= w) {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(usage_count), 0)::bigint \
             FROM billing_pipeline_minute_stats \
             WHERE bucket_1m >= $1",
        )
        .bind(recent_start)
        .fetch_one(&mut **tx)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(usage_total_count), 0)::bigint \
             FROM ( \
                 SELECT usage_total_count FROM usage_hourly_rollup \
                 WHERE bucket_hour >= $1 \
                 UNION ALL \
                 SELECT usage_total_count FROM usage_rollup_delta \
                 WHERE bucket_hour >= $1 \
             ) combined",
        )
        .bind(recent_start)
        .fetch_one(&mut **tx)
        .await?
    };
    usage_cnt += tail_usage;
    let ledger_cnt: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(item_count), 0)::bigint \
         FROM ledger_entries \
         WHERE entry_type = 'CHARGE' AND created_at >= $1",
    )
    .bind(since)
    .fetch_one(&mut **tx)
    .await?;
    Ok(FunnelCounts {
        usage_count: usage_cnt,
        ledger_count: ledger_cnt,
        residual_unavailable,
    })
}

async fn funnel_raw_fallback_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<FunnelCounts, FunnelQueryError> {
    ensure_usage_records_in_retention(since, now, retention_days, "计费漏斗全量明细回退")
        .map_err(FunnelQueryError::RetentionExceeded)?;
    let usage_cnt: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_records WHERE recorded_at >= $1")
            .bind(since)
            .fetch_one(&mut **tx)
            .await?;
    let ledger_cnt: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(item_count), 0)::bigint \
         FROM ledger_entries \
         WHERE entry_type = 'CHARGE' AND created_at >= $1",
    )
    .bind(since)
    .fetch_one(&mut **tx)
    .await?;
    Ok(FunnelCounts {
        usage_count: usage_cnt,
        ledger_count: ledger_cnt,
        residual_unavailable: false,
    })
}

/// 窗口内 `usage_records` 与 `ledger_entries` 漏斗计数分层加速查询（显式只读事务内 `SET LOCAL statement_timeout = '8s'`）。
///
/// - 短中周期（`<= 24h`）：读 `billing_pipeline_minute_stats` + `<60s` 首分钟残差；
/// - 长周期（`7d / 30d`）：`<1h` 首残差（超保留期跳过并置 `residual_unavailable = true`）
///   + `usage_hourly_rollup ∪ usage_rollup_delta` + 近 24h `billing_pipeline_minute_stats`；
/// - 账本计数走 `idx_ledger_entries_type_created` 覆盖索引 `SUM(item_count)`。
///
/// # Errors
///
/// 数据库查询超时、失败或回退路径早于保留期下界时返回错误（调用方不得写入缓存）。
pub async fn funnel_usage_and_ledger_counts(
    pool: &PgPool,
    is_short_medium: bool,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    retention_days: i32,
) -> Result<FunnelCounts, FunnelQueryError> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET LOCAL TRANSACTION READ ONLY; SET LOCAL statement_timeout = '8s';")
        .execute(&mut *tx)
        .await?;

    let min_wm = mazbri_billing::rollup::load_rollup_watermark(
        &mut *tx,
        mazbri_billing::rollup::PIPELINE_MINUTE_STATS_WATERMARK,
    )
    .await?;
    let hour_wm = mazbri_billing::rollup::load_rollup_watermark(
        &mut *tx,
        mazbri_billing::rollup::USAGE_HOURLY_ROLLUP_WATERMARK,
    )
    .await?;

    let counts = if is_short_medium && min_wm.is_some_and(|w| since >= w) {
        funnel_short_medium_in_tx(&mut tx, since, now, retention_days).await?
    } else if !is_short_medium && hour_wm.is_some_and(|w| since >= w) {
        funnel_long_range_in_tx(&mut tx, since, now, min_wm, retention_days).await?
    } else {
        funnel_raw_fallback_in_tx(&mut tx, since, now, retention_days).await?
    };

    tx.commit().await?;
    Ok(counts)
}

/// 窗口内尚未进入 `usage_records` 的在途/失败 `usage_outbox` 数量。
///
/// `NOT EXISTS` 放宽 `72 hours` 覆盖 L3 跨时段补单，走各日分区 `idx_usage_records_event_id` 唯一索引去重。
pub const UNRECORDED_INFLIGHT_OUTBOX_SQL: &str = "SELECT count(*) \
     FROM usage_outbox o \
     WHERE o.created_at >= $1 \
       AND o.status IN ('pending', 'processing', 'failed', 'dead_letter') \
       AND NOT EXISTS ( \
           SELECT 1 FROM usage_records r \
           WHERE r.recorded_at >= $1 - INTERVAL '72 hours' \
             AND r.event_id = o.event_id \
       )";

/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn unrecorded_inflight_outbox_count(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(UNRECORDED_INFLIGHT_OUTBOX_SQL)
        .bind(since)
        .fetch_one(pool)
        .await
}

/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn dead_letter_count(pool: &PgPool, since: DateTime<Utc>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM usage_outbox WHERE created_at >= $1 AND status = 'dead_letter'",
    )
    .bind(since)
    .fetch_one(pool)
    .await
}

/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn charge_failure_count(pool: &PgPool, since: DateTime<Utc>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM charge_failures WHERE created_at >= $1")
        .bind(since)
        .fetch_one(pool)
        .await
}

/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn recent_charge_failures(
    pool: &PgPool,
    since: DateTime<Utc>,
    page: Page,
) -> Result<Vec<ChargeFailureRow>, sqlx::Error> {
    sqlx::query_as::<_, ChargeFailureRow>(
        "SELECT f.id, f.queue_id, f.tenant_id, f.amount, f.error_message, f.attempt_number, \
         o.status::text AS queue_status, f.created_at \
         FROM charge_failures f LEFT JOIN usage_outbox o ON o.event_id = f.queue_id \
         WHERE f.created_at >= $1 ORDER BY f.created_at DESC, f.id DESC LIMIT $2 OFFSET $3",
    )
    .bind(since)
    .bind(page.limit)
    .bind(page.offset)
    .fetch_all(pool)
    .await
}

/// 死信：`usage_outbox` 中 `dead_letter` 状态的条目。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn recent_dead_letters(
    pool: &PgPool,
    since: DateTime<Utc>,
    page: Page,
) -> Result<Vec<DeadLetterRow>, sqlx::Error> {
    sqlx::query_as::<_, DeadLetterRow>(
        "SELECT 'usage_outbox' AS source, id::text AS id, tenant_id, retry_count, \
                error_message, created_at \
         FROM usage_outbox WHERE created_at >= $1 AND status = 'dead_letter' \
         ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
    )
    .bind(since)
    .bind(page.limit)
    .bind(page.offset)
    .fetch_all(pool)
    .await
}
