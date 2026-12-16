use super::mapping::{map_account_balance_row, map_bill_info, map_bill_line_item};
use super::transactions;
use super::{BillingRepository, PgBillingRepository};
use crate::rollup::{
    USAGE_HOURLY_ROLLUP_WATERMARK, ensure_usage_records_in_retention, floor_utc_hour,
    floor_utc_minute, load_rollup_watermark, minute_stats_shard, split_hourly_window,
};
use crate::service::{UsageOutboxEvent, UsageRecord};
use crate::types::{AdjustmentDirection, RecordUsageOutcome};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::{Postgres, Row, Transaction};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) const USAGE_SUMMARY_SQL: &str = "SELECT
    COUNT(*) as total_requests,
    COALESCE(SUM(request_size), 0)::BIGINT as total_bytes_in,
    COALESCE(SUM(response_size), 0)::BIGINT as total_bytes_out,
    COALESCE(SUM(billing_service_duration_ms), 0)::BIGINT as total_billing_service_duration_ms,
    COALESCE(SUM(billable_amount), 0) as total_cost
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0";

pub(crate) const USAGE_SUMMARY_ROLLUP_SQL: &str = "SELECT
    COALESCE(SUM(billable_call_count), 0)::BIGINT as total_requests,
    COALESCE(SUM(request_bytes), 0)::BIGINT as total_bytes_in,
    COALESCE(SUM(response_bytes), 0)::BIGINT as total_bytes_out,
    COALESCE(SUM(duration_ms), 0)::BIGINT as total_billing_service_duration_ms,
    COALESCE(SUM(revenue), 0) as total_cost
 FROM (
    SELECT billable_call_count, request_bytes, response_bytes, duration_ms, revenue
    FROM usage_hourly_rollup
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
    UNION ALL
    SELECT billable_call_count, request_bytes, response_bytes, duration_ms, revenue
    FROM usage_rollup_delta
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
 ) combined";

pub(crate) const BILL_ITEMS_FROM_USAGE_SQL: &str = "SELECT
    api_endpoint,
    COUNT(*) as call_count,
    COALESCE(SUM(billable_units), 0)::BIGINT as total_units,
    COALESCE(SUM(billable_amount), 0) as total_amount,
    MIN(unit_price) as unit_price
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0
 GROUP BY api_endpoint
 ORDER BY total_amount DESC, api_endpoint ASC";

pub(crate) const BILL_ITEMS_FROM_ROLLUP_SQL: &str = "SELECT
    api_endpoint,
    COALESCE(SUM(billable_call_count), 0)::BIGINT as call_count,
    COALESCE(SUM(billable_units), 0)::BIGINT as total_units,
    COALESCE(SUM(revenue), 0) as total_amount,
    MIN(min_unit_price) as unit_price
 FROM (
    SELECT api_endpoint, billable_call_count, billable_units, revenue, min_unit_price
    FROM usage_hourly_rollup
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
    UNION ALL
    SELECT api_endpoint, billable_call_count, billable_units, revenue, min_unit_price
    FROM usage_rollup_delta
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
 ) combined
 GROUP BY api_endpoint
 ORDER BY total_amount DESC, api_endpoint ASC";

pub(crate) const USAGE_BREAKDOWN_GROUPS_SQL: &str = "SELECT
    api_endpoint as category,
    COUNT(*) as request_count,
    COALESCE(SUM(billable_amount), 0) as cost
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0
 GROUP BY api_endpoint
 ORDER BY cost DESC";

pub(crate) const USAGE_BREAKDOWN_ROLLUP_SQL: &str = "SELECT
    api_endpoint as category,
    COALESCE(SUM(billable_call_count), 0)::BIGINT as request_count,
    COALESCE(SUM(revenue), 0) as cost
 FROM (
    SELECT api_endpoint, billable_call_count, revenue
    FROM usage_hourly_rollup
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
    UNION ALL
    SELECT api_endpoint, billable_call_count, revenue
    FROM usage_rollup_delta
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
 ) combined
 GROUP BY api_endpoint
 ORDER BY cost DESC";

async fn increment_usage_total_rollups_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    product_id: Option<&str>,
    api_endpoint: &str,
    recorded_at: DateTime<Utc>,
) -> Result<(), CoreError> {
    let bucket_hour = floor_utc_hour(recorded_at);
    let bucket_1m = floor_utc_minute(recorded_at);
    let shard = minute_stats_shard(tenant_id);
    sqlx::query(
        r"INSERT INTO mazbri_billing.usage_rollup_delta (
            bucket_hour, tenant_id, product_id, api_endpoint, usage_total_count
        ) VALUES ($1, $2, $3, $4, 1)",
    )
    .bind(bucket_hour)
    .bind(tenant_id)
    .bind(product_id.unwrap_or(""))
    .bind(api_endpoint)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    sqlx::query(
        r"INSERT INTO mazbri_billing.billing_pipeline_minute_stats
            (bucket_1m, shard, usage_count, ledger_charge_count)
        VALUES ($1, $2, 1, 0)
        ON CONFLICT (bucket_1m, shard) DO UPDATE SET
            usage_count = billing_pipeline_minute_stats.usage_count + 1",
    )
    .bind(bucket_1m)
    .bind(shard)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

/// 从事件 `UUID` 提取确定性的事件发生 UTC 时间（UUIDv7 精确到毫秒；非时序测试 UUID 归一至当日 UTC 零点，保障重试幂等）。
#[must_use]
pub(crate) fn deterministic_recorded_at(event_id: Uuid) -> DateTime<Utc> {
    if let Some(ts) = event_id.get_timestamp() {
        let (secs, nanos) = ts.to_unix();
        if let Ok(secs_i64) = i64::try_from(secs)
            && let Some(dt) = DateTime::from_timestamp(secs_i64, nanos)
        {
            return dt;
        }
    }
    Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("valid utc midnight")
        .and_utc()
}

async fn record_usage_with_event_id(
    pool: &sqlx::PgPool,
    record: &UsageRecord,
    units: i64,
    event_id: Uuid,
) -> Result<i64, CoreError> {
    let recorded_at = deterministic_recorded_at(event_id);
    let mut tx = pool.begin().await.map_err(PgBillingRepository::map_error)?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO usage_records (
            tenant_id, api_endpoint, response_status,
            request_size, response_size, billing_service_duration_ms,
            unit_price, billable_amount, billable_units,
            product_id, billing_code, event_id, recorded_at
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        ON CONFLICT (event_id, recorded_at) WHERE event_id IS NOT NULL DO NOTHING
        RETURNING id",
    )
    .bind(record.tenant_id)
    .bind(&record.api_endpoint)
    .bind(i32::from(record.response_status))
    .bind(record.request_size)
    .bind(record.response_size)
    .bind(record.billing_service_duration_ms)
    .bind(record.billing_result.unit_price)
    .bind(record.billing_result.amount)
    .bind(units)
    .bind(&record.product_id)
    .bind(record.billing_code)
    .bind(event_id)
    .bind(recorded_at)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    if let Some(id) = inserted {
        increment_usage_total_rollups_in_tx(
            &mut tx,
            record.tenant_id,
            record.product_id.as_deref(),
            &record.api_endpoint,
            recorded_at,
        )
        .await?;
        tx.commit().await.map_err(PgBillingRepository::map_error)?;
        return Ok(id);
    }
    let existing_id: i64 =
        sqlx::query_scalar("SELECT id FROM usage_records WHERE event_id = $1 AND recorded_at = $2")
            .bind(event_id)
            .bind(recorded_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(PgBillingRepository::map_error)?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(existing_id)
}

async fn compute_bill_items_from_usage(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<Vec<crate::service::BillLineItem>, CoreError> {
    let wm = load_rollup_watermark(pool, USAGE_HOURLY_ROLLUP_WATERMARK)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let split = split_hourly_window(period_start, period_end, wm);
    let mut merged: HashMap<String, (i64, i64, Option<Decimal>, Decimal)> = HashMap::new();
    let mut fold_rows = |rows: Vec<sqlx::postgres::PgRow>| {
        for r in rows {
            let ep: String = r.get("api_endpoint");
            let calls: i64 = r.get("call_count");
            let units: i64 = r.get("total_units");
            let price: Option<Decimal> = r.get("unit_price");
            let total: Decimal = r.get("total_amount");
            let entry = merged.entry(ep).or_insert((0, 0, None, Decimal::ZERO));
            entry.0 += calls;
            entry.1 += units;
            if let Some(p) = price {
                entry.2 = Some(entry.2.map_or(p, |cur| cur.min(p)));
            }
            entry.3 += total;
        }
    };
    if let Some((rs, re)) = split.rollup_range {
        let rows = sqlx::query(BILL_ITEMS_FROM_ROLLUP_SQL)
            .bind(tenant_id)
            .bind(rs)
            .bind(re)
            .fetch_all(pool)
            .await
            .map_err(PgBillingRepository::map_error)?;
        fold_rows(rows);
    }
    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "bill_items")
            .map_err(CoreError::Validation)?;
        let rows = sqlx::query(BILL_ITEMS_FROM_USAGE_SQL)
            .bind(tenant_id)
            .bind(start)
            .bind(end)
            .fetch_all(pool)
            .await
            .map_err(PgBillingRepository::map_error)?;
        fold_rows(rows);
    }
    let mut items: Vec<crate::service::BillLineItem> = merged
        .into_iter()
        .map(
            |(api_endpoint, (call_count, total_units, unit_price, total_amount))| {
                crate::service::BillLineItem {
                    api_endpoint,
                    call_count,
                    total_units,
                    unit_price: unit_price.unwrap_or(Decimal::ZERO),
                    total_amount,
                }
            },
        )
        .collect();
    items.sort_by(|a, b| {
        b.total_amount
            .cmp(&a.total_amount)
            .then_with(|| a.api_endpoint.cmp(&b.api_endpoint))
    });
    Ok(items)
}

#[async_trait]
impl BillingRepository for PgBillingRepository {
    async fn get_account_id(&self, tenant_id: Uuid) -> Result<Option<Uuid>, CoreError> {
        let result =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_optional(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
        Ok(result)
    }
    async fn record_usage(&self, record: &UsageRecord) -> Result<i64, CoreError> {
        if record.billing_result.amount < Decimal::ZERO {
            return Err(CoreError::Validation(format!(
                "Usage billable_amount must be non-negative, got {}",
                record.billing_result.amount
            )));
        }
        let units = i64::try_from(record.billing_result.units).map_err(|e| {
            CoreError::Validation(format!(
                "Billing units {} exceeds maximum representable value: {}",
                record.billing_result.units, e
            ))
        })?;
        if let Some(event_id) = record.event_id {
            return record_usage_with_event_id(&self.pool, record, units, event_id).await;
        }
        let mut tx = self.pool.begin().await.map_err(Self::map_error)?;
        let row = sqlx::query(
            "INSERT INTO usage_records (
                tenant_id, api_endpoint, response_status,
                request_size, response_size, billing_service_duration_ms,
                unit_price, billable_amount, billable_units,
                product_id, billing_code, event_id
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            RETURNING id, recorded_at",
        )
        .bind(record.tenant_id)
        .bind(&record.api_endpoint)
        .bind(i32::from(record.response_status))
        .bind(record.request_size)
        .bind(record.response_size)
        .bind(record.billing_service_duration_ms)
        .bind(record.billing_result.unit_price)
        .bind(record.billing_result.amount)
        .bind(units)
        .bind(&record.product_id)
        .bind(record.billing_code)
        .bind(record.event_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::map_error)?;
        let id: i64 = row.get("id");
        let recorded_at: DateTime<Utc> = row.get("recorded_at");
        increment_usage_total_rollups_in_tx(
            &mut tx,
            record.tenant_id,
            record.product_id.as_deref(),
            &record.api_endpoint,
            recorded_at,
        )
        .await?;
        tx.commit().await.map_err(Self::map_error)?;
        Ok(id)
    }
    async fn record_usage_and_charge(
        &self,
        record: &UsageRecord,
    ) -> Result<RecordUsageOutcome, CoreError> {
        transactions::record_usage_and_charge(self, record).await
    }
    async fn insert_usage_outbox(&self, event: &UsageOutboxEvent) -> Result<(), CoreError> {
        outbox_insert_query(event)?
            .execute(&*self.pool)
            .await
            .map_err(Self::map_error)?;
        Ok(())
    }
    async fn check_balance(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<super::AccountBalanceRow>, CoreError> {
        self.get_balance(tenant_id).await
    }
    async fn get_balance(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<super::AccountBalanceRow>, CoreError> {
        let row = sqlx::query(
            "SELECT balance, credit_limit, available_balance, billing_cycle
             FROM tenant_accounts
             WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(row.map(|r| map_account_balance_row(&r)))
    }
    async fn list_active_balances(&self, limit: i64) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
        let rows = sqlx::query(
            "SELECT tenant_id, available_balance
             FROM tenant_accounts
             WHERE status = 'active' AND available_balance > 0
             ORDER BY updated_at DESC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<Uuid, _>("tenant_id"),
                    r.get::<Decimal, _>("available_balance"),
                )
            })
            .collect())
    }
    async fn list_high_balances(
        &self,
        min_available: Decimal,
        limit: i64,
    ) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
        let rows = sqlx::query(
            "SELECT tenant_id, available_balance
             FROM tenant_accounts
             WHERE status = 'active' AND available_balance >= $1
             ORDER BY updated_at ASC
             LIMIT $2",
        )
        .bind(min_available)
        .bind(limit)
        .fetch_all(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<Uuid, _>("tenant_id"),
                    r.get::<Decimal, _>("available_balance"),
                )
            })
            .collect())
    }
    async fn get_bill(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> Result<Option<crate::service::BillInfo>, CoreError> {
        let row = sqlx::query(
            "SELECT id, tenant_id, status, total_amount, created_at, paid_at
             FROM bills WHERE id = $1 AND tenant_id = $2",
        )
        .bind(bill_id)
        .bind(tenant_id)
        .fetch_optional(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(row.map(|r| map_bill_info(&r)))
    }
    async fn list_bills(
        &self,
        tenant_id: Uuid,
        page_size: i32,
        start_time: Option<i64>,
        end_time: Option<i64>,
        status: Option<&str>,
    ) -> Result<Vec<crate::service::BillInfo>, CoreError> {
        const MAX_PAGE_SIZE: i32 = 100;
        if page_size <= 0 {
            return Err(CoreError::Validation(
                "page_size must be a positive integer".to_string(),
            ));
        }
        if page_size > MAX_PAGE_SIZE {
            return Err(CoreError::Validation(format!(
                "page_size must not exceed {MAX_PAGE_SIZE}"
            )));
        }
        let mut builder = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT id, tenant_id, status, total_amount, created_at, paid_at \
             FROM bills \
             WHERE tenant_id = ",
        );
        builder.push_bind(tenant_id);
        if let Some(start) = start_time {
            builder.push(" AND created_at >= to_timestamp(");
            builder.push_bind(start);
            builder.push(")");
        }
        if let Some(end) = end_time {
            builder.push(" AND created_at < to_timestamp(");
            builder.push_bind(end);
            builder.push(")");
        }
        if let Some(s) = status.filter(|s| !s.is_empty()) {
            builder.push(" AND status = ");
            builder.push_bind(s);
        }
        builder.push(" ORDER BY created_at DESC LIMIT ");
        builder.push_bind(i64::from(page_size));
        let rows = builder
            .build()
            .fetch_all(&*self.read_pool)
            .await
            .map_err(Self::map_error)?;
        Ok(rows.into_iter().map(|r| map_bill_info(&r)).collect())
    }
    async fn get_usage_summary(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> Result<crate::service::UsageSummaryInfo, CoreError> {
        let Some(t_start) = DateTime::from_timestamp(start_time, 0) else {
            return Err(CoreError::Validation(format!(
                "invalid start_time: {start_time}"
            )));
        };
        let Some(t_end) = DateTime::from_timestamp(end_time, 0) else {
            return Err(CoreError::Validation(format!(
                "invalid end_time: {end_time}"
            )));
        };
        let wm = load_rollup_watermark(&*self.read_pool, USAGE_HOURLY_ROLLUP_WATERMARK)
            .await
            .map_err(Self::map_error)?;
        let split = split_hourly_window(t_start, t_end, wm);

        let mut summary = crate::service::UsageSummaryInfo {
            total_requests: 0,
            total_bytes_in: 0,
            total_bytes_out: 0,
            total_billing_service_duration_ms: 0,
            total_cost: Decimal::ZERO,
        };
        if let Some((rs, re)) = split.rollup_range {
            let row = sqlx::query(USAGE_SUMMARY_ROLLUP_SQL)
                .bind(tenant_id)
                .bind(rs)
                .bind(re)
                .fetch_one(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
            summary.total_requests += row.get::<i64, _>("total_requests");
            summary.total_bytes_in += row.get::<i64, _>("total_bytes_in");
            summary.total_bytes_out += row.get::<i64, _>("total_bytes_out");
            summary.total_billing_service_duration_ms +=
                row.get::<i64, _>("total_billing_service_duration_ms");
            summary.total_cost += row.get::<Decimal, _>("total_cost");
        }
        let now = Utc::now();
        for (start, end) in split.residuals() {
            ensure_usage_records_in_retention(
                start,
                now,
                self.usage_records_retention_days(),
                "usage_summary",
            )
            .map_err(CoreError::Validation)?;
            let row = sqlx::query(USAGE_SUMMARY_SQL)
                .bind(tenant_id)
                .bind(start)
                .bind(end)
                .fetch_one(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
            summary.total_requests += row.get::<i64, _>("total_requests");
            summary.total_bytes_in += row.get::<i64, _>("total_bytes_in");
            summary.total_bytes_out += row.get::<i64, _>("total_bytes_out");
            summary.total_billing_service_duration_ms +=
                row.get::<i64, _>("total_billing_service_duration_ms");
            summary.total_cost += row.get::<Decimal, _>("total_cost");
        }
        Ok(summary)
    }
    async fn get_bill_items(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> Result<Vec<crate::service::BillLineItem>, CoreError> {
        let bill_row = sqlx::query(
            "SELECT billing_period_start, billing_period_end
             FROM bills
             WHERE id = $1 AND tenant_id = $2",
        )
        .bind(bill_id)
        .bind(tenant_id)
        .fetch_optional(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        let Some(bill_row) = bill_row else {
            return Err(CoreError::NotFound {
                resource: "bill".to_string(),
                id: bill_id.to_string(),
            });
        };
        let snapshot_rows = sqlx::query(
            "SELECT
                description AS api_endpoint,
                quantity AS call_count,
                total_units,
                total AS total_amount,
                unit_price
             FROM bill_items
             WHERE bill_id = $1
             ORDER BY id ASC",
        )
        .bind(bill_id)
        .fetch_all(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        if !snapshot_rows.is_empty() {
            return Ok(snapshot_rows
                .into_iter()
                .map(|r| map_bill_line_item(&r))
                .collect());
        }
        let period_start: chrono::DateTime<chrono::Utc> = bill_row.get("billing_period_start");
        let period_end: chrono::DateTime<chrono::Utc> = bill_row.get("billing_period_end");
        compute_bill_items_from_usage(
            &self.read_pool,
            tenant_id,
            period_start,
            period_end,
            self.usage_records_retention_days(),
        )
        .await
    }
    async fn get_usage_breakdown(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> Result<Vec<crate::service::UsageBreakdownItem>, CoreError> {
        let Some(t_start) = DateTime::from_timestamp(start_time, 0) else {
            return Err(CoreError::Validation(format!(
                "invalid start_time: {start_time}"
            )));
        };
        let Some(t_end) = DateTime::from_timestamp(end_time, 0) else {
            return Err(CoreError::Validation(format!(
                "invalid end_time: {end_time}"
            )));
        };
        let wm = load_rollup_watermark(&*self.read_pool, USAGE_HOURLY_ROLLUP_WATERMARK)
            .await
            .map_err(Self::map_error)?;
        let split = split_hourly_window(t_start, t_end, wm);

        let mut merged: HashMap<String, (i64, Decimal)> = HashMap::new();
        let mut fold_rows = |rows: Vec<sqlx::postgres::PgRow>| {
            for r in rows {
                let category: String = r.get("category");
                let request_count: i64 = r.get("request_count");
                let cost: Decimal = r.get("cost");
                let entry = merged.entry(category).or_insert((0, Decimal::ZERO));
                entry.0 += request_count;
                entry.1 += cost;
            }
        };
        if let Some((rs, re)) = split.rollup_range {
            let rows = sqlx::query(USAGE_BREAKDOWN_ROLLUP_SQL)
                .bind(tenant_id)
                .bind(rs)
                .bind(re)
                .fetch_all(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
            fold_rows(rows);
        }
        let now = Utc::now();
        for (start, end) in split.residuals() {
            ensure_usage_records_in_retention(
                start,
                now,
                self.usage_records_retention_days(),
                "usage_breakdown",
            )
            .map_err(CoreError::Validation)?;
            let rows = sqlx::query(USAGE_BREAKDOWN_GROUPS_SQL)
                .bind(tenant_id)
                .bind(start)
                .bind(end)
                .fetch_all(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
            fold_rows(rows);
        }
        let total_cost: Decimal = merged.values().map(|(_, c)| *c).sum();
        let mut items: Vec<crate::service::UsageBreakdownItem> = merged
            .into_iter()
            .map(|(category, (request_count, cost))| {
                let percentage = crate::metrics::decimal_ratio_to_percentage_f64(cost, total_cost);
                crate::service::UsageBreakdownItem {
                    category,
                    request_count,
                    cost,
                    percentage,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            b.cost
                .cmp(&a.cost)
                .then_with(|| a.category.cmp(&b.category))
        });
        Ok(items)
    }
    async fn account_exists(&self, tenant_id: Uuid) -> Result<bool, CoreError> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tenant_accounts WHERE tenant_id = $1)")
                .bind(tenant_id)
                .fetch_one(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
        Ok(exists)
    }
    async fn deduct_balance(&self, tenant_id: Uuid, amount: Decimal) -> Result<Decimal, CoreError> {
        transactions::deduct_balance(self, tenant_id, amount).await
    }
    async fn generate_bill(
        &self,
        tenant_id: Uuid,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
    ) -> Result<Uuid, CoreError> {
        transactions::generate_bill(self, tenant_id, period_start, period_end).await
    }
    async fn create_adjustment(
        &self,
        tenant_id: Uuid,
        amount: Decimal,
        direction: AdjustmentDirection,
        allow_overdraft: bool,
        description: &str,
    ) -> Result<Uuid, CoreError> {
        transactions::create_adjustment(
            self,
            tenant_id,
            amount,
            direction,
            allow_overdraft,
            description,
        )
        .await
    }
}

/// Idempotent outbox insert (`ON CONFLICT (event_id) DO NOTHING`); usable with any executor
/// (pool or transaction). Fingerprint-based transport retries and Redpanda redeliveries share
/// `event_id`, so a duplicate can never create a second charge.
pub(crate) fn outbox_insert_query(
    event: &UsageOutboxEvent,
) -> Result<sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>, CoreError> {
    if event.billing_result.amount < Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Outbox billable_amount must be non-negative, got {}",
            event.billing_result.amount
        )));
    }
    let units = i64::try_from(event.billing_result.units).map_err(|e| {
        CoreError::Validation(format!(
            "Billing units {} exceeds maximum representable value: {}",
            event.billing_result.units, e
        ))
    })?;
    Ok(sqlx::query(
        "INSERT INTO usage_outbox (
            event_id, request_id, tenant_id, account_id, product_id,
            api_endpoint, http_method, response_status, request_size,
            response_size, billing_service_duration_ms, unit_price,
            billable_units, billable_amount, billing_code, trace_parent
        ) VALUES (
            $1, $2, $3, $4, $5,
            $6, $7, $8, $9,
            $10, $11, $12,
            $13, $14, $15, $16
        )
        ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event.event_id)
    .bind(&event.request_id)
    .bind(event.tenant_id)
    .bind(event.account_id)
    .bind(&event.product_id)
    .bind(&event.api_endpoint)
    .bind(&event.http_method)
    .bind(i32::from(event.response_status))
    .bind(event.request_size)
    .bind(event.response_size)
    .bind(event.billing_service_duration_ms)
    .bind(event.billing_result.unit_price)
    .bind(units)
    .bind(event.billing_result.amount)
    .bind(event.billing_code)
    .bind(&event.trace_parent))
}

#[cfg(test)]
mod query_predicate_tests {
    use super::{
        BILL_ITEMS_FROM_ROLLUP_SQL, BILL_ITEMS_FROM_USAGE_SQL, USAGE_BREAKDOWN_GROUPS_SQL,
        USAGE_BREAKDOWN_ROLLUP_SQL, USAGE_SUMMARY_ROLLUP_SQL, USAGE_SUMMARY_SQL,
    };

    #[test]
    fn usage_queries_enforce_charged_predicate_and_half_open_window() {
        for sql in [
            USAGE_SUMMARY_SQL,
            BILL_ITEMS_FROM_USAGE_SQL,
            USAGE_BREAKDOWN_GROUPS_SQL,
        ] {
            assert!(
                sql.contains("charge_status = 'charged'"),
                "missing charged predicate: {sql}"
            );
            assert!(
                sql.contains("billable_amount > 0"),
                "missing positive billable_amount predicate: {sql}"
            );
            assert!(
                !sql.contains("recorded_at <="),
                "must use half-open < end, not <= end: {sql}"
            );
            assert!(
                sql.contains("recorded_at < "),
                "missing half-open < end bound: {sql}"
            );
        }
        for sql in [
            USAGE_SUMMARY_ROLLUP_SQL,
            BILL_ITEMS_FROM_ROLLUP_SQL,
            USAGE_BREAKDOWN_ROLLUP_SQL,
        ] {
            assert!(
                sql.contains("FROM usage_hourly_rollup") && sql.contains("FROM usage_rollup_delta"),
                "missing rollup + delta union: {sql}"
            );
            assert!(
                sql.contains("billable_call_count > 0"),
                "missing billable_call_count > 0: {sql}"
            );
            assert!(
                sql.contains("bucket_hour >= $2") && sql.contains("bucket_hour < $3"),
                "missing half-open bucket_hour bounds: {sql}"
            );
        }
    }
}
