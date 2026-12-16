use chrono::{DateTime, Utc};
use uuid::Uuid;

pub const USAGE_HOURLY_ROLLUP_WATERMARK: &str = "usage_hourly_rollup";
pub const PIPELINE_MINUTE_STATS_WATERMARK: &str = "pipeline_minute_stats";

/// `usage_records` 按日分区默认保留天数（与 `cleanup.usage_records_retention_days` 对齐）。
pub const DEFAULT_USAGE_RECORDS_RETENTION_DAYS: i32 = 7;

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
    RETURNING d.day, d.tenant_id, d.product_id, d.revenue
),
agg AS (
    SELECT
        day, tenant_id, product_id,
        SUM(revenue)::NUMERIC(18, 6) AS revenue
    FROM drained
    GROUP BY day, tenant_id, product_id
),
upserted AS (
    INSERT INTO mazbri_billing.daily_revenue_cost
        (day, tenant_id, product_id, supplier_code, revenue, cost, has_cost, updated_at)
    SELECT
        day, tenant_id, product_id, '', revenue, 0::numeric(18, 6), false, NOW()
    FROM agg
    ORDER BY day, tenant_id, product_id
    ON CONFLICT (day, tenant_id, product_id, supplier_code) DO UPDATE SET
        revenue = daily_revenue_cost.revenue + EXCLUDED.revenue,
        updated_at = NOW()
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

/// `usage_records` 按日分区保留下界（与 `maintain_usage_records_partitions` 对齐：
/// `(now_utc_date - retention_days) 00:00:00Z`，早于该时刻的分区已被 DROP）。
#[must_use]
pub fn usage_records_retention_lower_bound(
    now: DateTime<Utc>,
    retention_days: i32,
) -> DateTime<Utc> {
    let days = i64::from(retention_days.max(1));
    let lower_day = now.date_naive() - chrono::Duration::days(days);
    lower_day.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// 校验直扫 `usage_records` 的起点不早于分区保留下界，防止静默扫描已淘汰分区返回 0。
///
/// # Errors
///
/// `start < usage_records_retention_lower_bound(now, retention_days)` 时返回明确中文说明。
pub fn ensure_usage_records_in_retention(
    start: DateTime<Utc>,
    now: DateTime<Utc>,
    retention_days: i32,
    context: &str,
) -> Result<(), String> {
    let days = retention_days.max(1);
    let lower_bound = usage_records_retention_lower_bound(now, days);
    if start < lower_bound {
        return Err(format!(
            "{context} 需要查询 {start} 起点的计费明细，但 usage_records 仅保留近 {days} 天（保留下界 {lower_bound}）"
        ));
    }
    Ok(())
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

/// Half-open `[t_start, t_end)` decomposition into an exact hourly rollup window plus
/// optional leading/trailing sub-hour (or pre-watermark) residual windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HourlyWindowSplit {
    pub rollup_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub head_residual: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub tail_residual: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl HourlyWindowSplit {
    pub fn residuals(&self) -> impl Iterator<Item = (DateTime<Utc>, DateTime<Utc>)> {
        self.head_residual.into_iter().chain(self.tail_residual)
    }
}

/// Split `[t_start, t_end)` against `usage_hourly_rollup`'s `watermark_ts`.
///
/// Full-hour queries (including all Asia/Shanghai `00:00+08 == 16:00Z` calendar-day windows)
/// covered by the watermark yield `head_residual = None` and `tail_residual = None`.
#[must_use]
pub fn split_hourly_window(
    t_start: DateTime<Utc>,
    t_end: DateTime<Utc>,
    watermark_ts: Option<DateTime<Utc>>,
) -> HourlyWindowSplit {
    if t_start >= t_end {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: None,
            tail_residual: None,
        };
    }
    let Some(wm) = watermark_ts else {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        };
    };
    if t_end <= wm {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        };
    }
    let cov_start = t_start.max(wm);
    let h_start = ceil_utc_hour(cov_start);
    let h_end = floor_utc_hour(t_end);
    if h_start < h_end {
        HourlyWindowSplit {
            rollup_range: Some((h_start, h_end)),
            head_residual: (t_start < h_start).then_some((t_start, h_start)),
            tail_residual: (h_end < t_end).then_some((h_end, t_end)),
        }
    } else {
        HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        }
    }
}

/// Read a named rollup watermark timestamp from `billing_rollup_watermarks`.
///
/// Returns `Ok(None)` when the watermark row is absent (callers fall back to raw tables).
///
/// # Errors
///
/// Propagates underlying PostgreSQL query errors.
pub async fn load_rollup_watermark<'e, E>(
    executor: E,
    name: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar("SELECT watermark_ts FROM billing_rollup_watermarks WHERE name = $1")
        .bind(name)
        .fetch_optional(executor)
        .await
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
        assert_eq!(floor_utc_minute(exact), exact);
        assert_eq!(ceil_utc_minute(exact), exact);

        let sub = dt("2026-12-09T16:00:00.001Z");
        assert_eq!(floor_utc_hour(sub), exact);
        assert_eq!(ceil_utc_hour(sub), dt("2026-12-09T17:00:00Z"));
        assert_eq!(floor_utc_minute(sub), exact);
        assert_eq!(ceil_utc_minute(sub), dt("2026-12-09T16:01:00Z"));
    }

    #[test]
    fn split_hourly_window_handles_exact_day_residuals_and_watermark() {
        let wm = Some(dt("1970-01-01T00:00:00Z"));
        let day_start = dt("2026-12-08T16:00:00Z");
        let day_end = dt("2026-12-09T16:00:00Z");

        // Exact Shanghai day -> 100% rollup, zero residuals
        let full = split_hourly_window(day_start, day_end, wm);
        assert_eq!(full.rollup_range, Some((day_start, day_end)));
        assert_eq!(full.head_residual, None);
        assert_eq!(full.tail_residual, None);

        // No watermark -> raw fallback
        let no_wm = split_hourly_window(day_start, day_end, None);
        assert_eq!(no_wm.rollup_range, None);
        assert_eq!(no_wm.head_residual, Some((day_start, day_end)));
        assert_eq!(no_wm.tail_residual, None);

        // Partial boundaries -> head + rollup + tail
        let p_start = dt("2026-12-08T16:15:00Z");
        let p_end = dt("2026-12-09T16:45:00Z");
        let partial = split_hourly_window(p_start, p_end, wm);
        assert_eq!(
            partial.head_residual,
            Some((p_start, dt("2026-12-08T17:00:00Z")))
        );
        assert_eq!(
            partial.rollup_range,
            Some((dt("2026-12-08T17:00:00Z"), dt("2026-12-09T16:00:00Z")))
        );
        assert_eq!(
            partial.tail_residual,
            Some((dt("2026-12-09T16:00:00Z"), p_end))
        );

        // Watermark in the middle -> head covers pre-watermark, rollup covers post-watermark
        let mid_wm = Some(dt("2026-12-09T00:00:00Z"));
        let straddle = split_hourly_window(day_start, day_end, mid_wm);
        assert_eq!(
            straddle.head_residual,
            Some((day_start, dt("2026-12-09T00:00:00Z")))
        );
        assert_eq!(
            straddle.rollup_range,
            Some((dt("2026-12-09T00:00:00Z"), day_end))
        );
        assert_eq!(straddle.tail_residual, None);

        // Sub-hour window -> raw fallback
        let short = split_hourly_window(dt("2026-12-09T16:10:00Z"), dt("2026-12-09T16:25:00Z"), wm);
        assert_eq!(short.rollup_range, None);
        assert_eq!(
            short.head_residual,
            Some((dt("2026-12-09T16:10:00Z"), dt("2026-12-09T16:25:00Z")))
        );
    }

    #[test]
    fn retention_lower_bound_and_guard_match_partition_drop_boundary() {
        let now = dt("2026-12-16T08:30:00Z");
        let lower = usage_records_retention_lower_bound(now, 7);
        assert_eq!(lower, dt("2026-12-09T00:00:00Z"));
        assert!(ensure_usage_records_in_retention(lower, now, 7, "test").is_ok());
        assert!(
            ensure_usage_records_in_retention(dt("2026-12-08T23:59:59Z"), now, 7, "test").is_err()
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
    }
}
