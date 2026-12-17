use chrono::{DateTime, Utc};
use uuid::Uuid;

/// `billing_event_dedup` 按日分区默认保留天数（与 `cleanup.dedup_retention_days` 对齐，最短覆盖 72h）。
pub const DEFAULT_DEDUP_RETENTION_DAYS: i32 = 3;

/// 多副本折叠 `usage_rollup_delta` / `daily_revenue_cost_delta` 的 PG 事务级咨询锁键。
pub const ROLLUP_DELTA_FOLD_LOCK_KEY: i64 = 0x4d41_5a42_5249_5246;
/// 单批折叠增量行数上限，防止长时间断流后单事务过大。
pub const ROLLUP_DELTA_FOLD_BATCH_LIMIT: i64 = 50_000;
const ROLLUP_DELTA_FOLD_MAX_BATCHES_PER_TICK: usize = 20;

/// 折叠 `usage_rollup_delta` 到 `usage_hourly_rollup` 的原子 CTE（单事务 `DELETE ... RETURNING` + `ON CONFLICT DO UPDATE`）。
pub const FOLD_USAGE_ROLLUP_DELTA_SQL: &str = r"
WITH picked AS (
    SELECT id
    FROM mazbri_billing.usage_rollup_delta
    ORDER BY id ASC
    LIMIT $1
),
drained AS (
    DELETE FROM mazbri_billing.usage_rollup_delta d
    USING picked p
    WHERE d.id = p.id
    RETURNING d.bucket_hour, d.tenant_id, d.product_id, d.api_endpoint,
              d.usage_total_count, d.charged_total_count, d.billable_call_count,
              d.billable_units, d.request_bytes, d.response_bytes, d.duration_ms,
              d.revenue, d.min_unit_price
),
agg AS (
    SELECT
        bucket_hour, tenant_id, product_id, api_endpoint,
        SUM(usage_total_count)::BIGINT   AS usage_total_count,
        SUM(charged_total_count)::BIGINT AS charged_total_count,
        SUM(billable_call_count)::BIGINT AS billable_call_count,
        SUM(billable_units)::BIGINT      AS billable_units,
        SUM(request_bytes)::BIGINT       AS request_bytes,
        SUM(response_bytes)::BIGINT      AS response_bytes,
        SUM(duration_ms)::BIGINT         AS duration_ms,
        SUM(revenue)::NUMERIC(18, 6)     AS revenue,
        MIN(min_unit_price)              AS min_unit_price
    FROM drained
    GROUP BY bucket_hour, tenant_id, product_id, api_endpoint
),
upserted AS (
    INSERT INTO mazbri_billing.usage_hourly_rollup (
        bucket_hour, tenant_id, product_id, api_endpoint,
        usage_total_count, charged_total_count, billable_call_count, billable_units,
        request_bytes, response_bytes, duration_ms, revenue, min_unit_price, updated_at
    )
    SELECT
        bucket_hour, tenant_id, product_id, api_endpoint,
        usage_total_count, charged_total_count, billable_call_count, billable_units,
        request_bytes, response_bytes, duration_ms, revenue, min_unit_price, NOW()
    FROM agg
    ORDER BY bucket_hour, tenant_id, product_id, api_endpoint
    ON CONFLICT (bucket_hour, tenant_id, product_id, api_endpoint) DO UPDATE SET
        usage_total_count   = usage_hourly_rollup.usage_total_count   + EXCLUDED.usage_total_count,
        charged_total_count = usage_hourly_rollup.charged_total_count + EXCLUDED.charged_total_count,
        billable_call_count = usage_hourly_rollup.billable_call_count + EXCLUDED.billable_call_count,
        billable_units      = usage_hourly_rollup.billable_units      + EXCLUDED.billable_units,
        request_bytes       = usage_hourly_rollup.request_bytes       + EXCLUDED.request_bytes,
        response_bytes      = usage_hourly_rollup.response_bytes      + EXCLUDED.response_bytes,
        duration_ms         = usage_hourly_rollup.duration_ms         + EXCLUDED.duration_ms,
        revenue             = usage_hourly_rollup.revenue             + EXCLUDED.revenue,
        min_unit_price      = CASE
            WHEN usage_hourly_rollup.min_unit_price IS NULL THEN EXCLUDED.min_unit_price
            WHEN EXCLUDED.min_unit_price IS NULL THEN usage_hourly_rollup.min_unit_price
            ELSE LEAST(usage_hourly_rollup.min_unit_price, EXCLUDED.min_unit_price)
        END,
        updated_at          = NOW()
    RETURNING 1
)
SELECT (SELECT COUNT(*)::BIGINT FROM drained) AS drained_count
FROM (SELECT COUNT(*) FROM upserted) _u
";

/// 折叠 `daily_revenue_cost_delta` 到 `daily_revenue_cost` 的原子 CTE。
pub const FOLD_DAILY_REVENUE_COST_DELTA_SQL: &str = r"
WITH picked AS (
    SELECT id
    FROM mazbri_billing.daily_revenue_cost_delta
    ORDER BY id ASC
    LIMIT $1
),
drained AS (
    DELETE FROM mazbri_billing.daily_revenue_cost_delta d
    USING picked p
    WHERE d.id = p.id
    RETURNING d.day, d.tenant_id, d.product_id, d.revenue,
              d.cbpro_revenue, d.cache_revenue, d.saved_upstream_cost
),
agg AS (
    SELECT
        day, tenant_id, product_id,
        SUM(revenue)::NUMERIC(18, 6) AS revenue,
        SUM(cbpro_revenue)::NUMERIC(18, 6) AS cbpro_revenue,
        SUM(cache_revenue)::NUMERIC(18, 6) AS cache_revenue,
        SUM(saved_upstream_cost)::NUMERIC(18, 6) AS saved_upstream_cost
    FROM drained
    GROUP BY day, tenant_id, product_id
),
upserted AS (
    INSERT INTO mazbri_billing.daily_revenue_cost
        (day, tenant_id, product_id, supplier_code, revenue,
         cbpro_revenue, cache_revenue, saved_upstream_cost,
         cost, has_cost, updated_at)
    SELECT
        day, tenant_id, product_id, '', revenue,
        cbpro_revenue, cache_revenue, saved_upstream_cost,
        0::numeric(18, 6), false, NOW()
    FROM agg
    ORDER BY day, tenant_id, product_id
    ON CONFLICT (day, tenant_id, product_id, supplier_code) DO UPDATE SET
        revenue             = daily_revenue_cost.revenue + EXCLUDED.revenue,
        cbpro_revenue       = daily_revenue_cost.cbpro_revenue + EXCLUDED.cbpro_revenue,
        cache_revenue       = daily_revenue_cost.cache_revenue + EXCLUDED.cache_revenue,
        saved_upstream_cost = daily_revenue_cost.saved_upstream_cost + EXCLUDED.saved_upstream_cost,
        updated_at          = NOW()
    RETURNING 1
)
SELECT (SELECT COUNT(*)::BIGINT FROM drained) AS drained_count
FROM (SELECT COUNT(*) FROM upserted) _u
";

/// 单轮增量折叠统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RollupFoldStats {
    pub usage_rows_folded: i64,
    pub daily_rows_folded: i64,
    pub skipped_lock_busy: bool,
}

/// `billing_event_dedup` 按日分区保留下界（与 `maintain_billing_event_dedup_partitions` 对齐：
/// `(now_utc_date - retention_days) 00:00:00Z`，早于该时刻的分区已被 DROP）。
#[must_use]
pub fn dedup_retention_lower_bound(now: DateTime<Utc>, retention_days: i32) -> DateTime<Utc> {
    let days = i64::from(retention_days.max(1));
    let lower_day = now.date_naive() - chrono::Duration::days(days);
    lower_day.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// Returns `true` when `dt` lies exactly on a UTC hour boundary (`HH:00:00.000Z`).
#[must_use]
pub fn is_utc_hour_aligned(dt: DateTime<Utc>) -> bool {
    floor_utc_hour(dt) == dt
}

/// 以非阻塞 `pg_try_advisory_xact_lock` 多副本互斥折叠 `usage_rollup_delta` 与 `daily_revenue_cost_delta`。
///
/// # Errors
///
/// 底层 PostgreSQL 执行失败时返回错误。
pub async fn fold_rollup_deltas_once(pool: &sqlx::PgPool) -> Result<RollupFoldStats, sqlx::Error> {
    let mut stats = RollupFoldStats::default();
    for _ in 0..ROLLUP_DELTA_FOLD_MAX_BATCHES_PER_TICK {
        let mut tx = pool.begin().await?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(ROLLUP_DELTA_FOLD_LOCK_KEY)
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            tx.rollback().await?;
            if stats.usage_rows_folded == 0 && stats.daily_rows_folded == 0 {
                stats.skipped_lock_busy = true;
            }
            return Ok(stats);
        }
        let usage_drained: i64 = sqlx::query_scalar(FOLD_USAGE_ROLLUP_DELTA_SQL)
            .bind(ROLLUP_DELTA_FOLD_BATCH_LIMIT)
            .fetch_one(&mut *tx)
            .await?;
        let daily_drained: i64 = sqlx::query_scalar(FOLD_DAILY_REVENUE_COST_DELTA_SQL)
            .bind(ROLLUP_DELTA_FOLD_BATCH_LIMIT)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        stats.usage_rows_folded = stats.usage_rows_folded.saturating_add(usage_drained);
        stats.daily_rows_folded = stats.daily_rows_folded.saturating_add(daily_drained);
        if usage_drained < ROLLUP_DELTA_FOLD_BATCH_LIMIT
            && daily_drained < ROLLUP_DELTA_FOLD_BATCH_LIMIT
        {
            break;
        }
    }
    Ok(stats)
}

/// Truncate a UTC timestamp down to its enclosing UTC hour boundary (`HH:00:00Z`).
#[must_use]
pub fn floor_utc_hour(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floored = dt.timestamp().div_euclid(3600) * 3600;
    DateTime::from_timestamp(floored, 0).unwrap_or(dt)
}

/// Round a UTC timestamp up to the smallest UTC hour boundary `>= dt`.
#[must_use]
pub fn ceil_utc_hour(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_utc_hour(dt);
    if floor == dt {
        floor
    } else {
        floor + chrono::Duration::hours(1)
    }
}

/// Truncate a UTC timestamp down to its enclosing UTC minute boundary (`HH:MM:00Z`).
#[must_use]
pub fn floor_utc_minute(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floored = dt.timestamp().div_euclid(60) * 60;
    DateTime::from_timestamp(floored, 0).unwrap_or(dt)
}

/// Round a UTC timestamp up to the smallest UTC minute boundary `>= dt`.
#[must_use]
pub fn ceil_utc_minute(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_utc_minute(dt);
    if floor == dt {
        floor
    } else {
        floor + chrono::Duration::minutes(1)
    }
}

/// Deterministic 16-way shard index (`0..=15`) for `billing_pipeline_minute_stats`.
#[must_use]
pub fn minute_stats_shard(tenant_id: Uuid) -> i16 {
    i16::try_from(tenant_id.as_u128() & 0x0f).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).expect("rfc3339").to_utc()
    }

    #[test]
    fn hour_and_minute_rounding_handles_exact_and_fractional_timestamps() {
        let exact = dt("2026-12-09T16:00:00Z");
        assert_eq!(floor_utc_hour(exact), exact);
        assert_eq!(ceil_utc_hour(exact), exact);
        assert!(is_utc_hour_aligned(exact));
        assert_eq!(floor_utc_minute(exact), exact);
        assert_eq!(ceil_utc_minute(exact), exact);

        let sub = dt("2026-12-09T16:00:00.001Z");
        assert_eq!(floor_utc_hour(sub), exact);
        assert_eq!(ceil_utc_hour(sub), dt("2026-12-09T17:00:00Z"));
        assert!(!is_utc_hour_aligned(sub));
        assert_eq!(floor_utc_minute(sub), exact);
        assert_eq!(ceil_utc_minute(sub), dt("2026-12-09T16:01:00Z"));
    }

    #[test]
    fn dedup_retention_lower_bound_matches_partition_drop_boundary() {
        let now = dt("2026-12-16T08:30:00Z");
        assert_eq!(
            dedup_retention_lower_bound(now, DEFAULT_DEDUP_RETENTION_DAYS),
            dt("2026-12-13T00:00:00Z")
        );
        assert_eq!(
            dedup_retention_lower_bound(now, 0),
            dt("2026-12-15T00:00:00Z")
        );
    }

    #[test]
    fn rollup_delta_fold_sql_drains_and_upserts_atomically() {
        assert!(
            FOLD_USAGE_ROLLUP_DELTA_SQL.contains("DELETE FROM mazbri_billing.usage_rollup_delta")
        );
        assert!(
            FOLD_USAGE_ROLLUP_DELTA_SQL.contains("INSERT INTO mazbri_billing.usage_hourly_rollup")
        );
        assert!(
            FOLD_USAGE_ROLLUP_DELTA_SQL
                .contains("ON CONFLICT (bucket_hour, tenant_id, product_id, api_endpoint)")
        );
        assert!(
            FOLD_DAILY_REVENUE_COST_DELTA_SQL
                .contains("DELETE FROM mazbri_billing.daily_revenue_cost_delta")
        );
        assert!(
            FOLD_DAILY_REVENUE_COST_DELTA_SQL
                .contains("INSERT INTO mazbri_billing.daily_revenue_cost")
        );
        assert!(
            FOLD_DAILY_REVENUE_COST_DELTA_SQL
                .contains("ON CONFLICT (day, tenant_id, product_id, supplier_code)")
        );
        assert!(FOLD_DAILY_REVENUE_COST_DELTA_SQL.contains("cbpro_revenue"));
        assert!(FOLD_DAILY_REVENUE_COST_DELTA_SQL.contains("cache_revenue"));
        assert!(FOLD_DAILY_REVENUE_COST_DELTA_SQL.contains("saved_upstream_cost"));
    }
}
