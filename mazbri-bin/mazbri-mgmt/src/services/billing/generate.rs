use super::{BillingError, DateTime, Decimal, PgPool, Row, Serialize, Utc, error, repo};
use mazbri_billing::rollup::{
    DEFAULT_USAGE_RECORDS_RETENTION_DAYS, USAGE_HOURLY_ROLLUP_WATERMARK,
    ensure_usage_records_in_retention, load_rollup_watermark, split_hourly_window,
};
use std::collections::HashMap;

const CUSTOMER_BILL_SNAPSHOT_USAGE_SQL: &str = "SELECT
    api_endpoint,
    COUNT(*) as quantity,
    COALESCE(SUM(billable_units), 0)::BIGINT as total_units,
    MIN(unit_price) as unit_price,
    COALESCE(SUM(billable_amount), 0) as total
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0
 GROUP BY api_endpoint
 ORDER BY total DESC, api_endpoint ASC";

const CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL: &str = "SELECT
    api_endpoint,
    COALESCE(SUM(billable_call_count), 0)::BIGINT as quantity,
    COALESCE(SUM(billable_units), 0)::BIGINT as total_units,
    MIN(min_unit_price) as unit_price,
    COALESCE(SUM(revenue), 0) as total
 FROM (
    SELECT api_endpoint, billable_call_count, billable_units, min_unit_price, revenue
    FROM usage_hourly_rollup
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
    UNION ALL
    SELECT api_endpoint, billable_call_count, billable_units, min_unit_price, revenue
    FROM usage_rollup_delta
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
 ) combined
 GROUP BY api_endpoint
 ORDER BY total DESC, api_endpoint ASC";

/// Atomically generates (or updates active non-cancelled) customer bill header AND snapshots
/// `bill_items` in a single PostgreSQL transaction using `charge_status = 'charged' AND billable_amount > 0`
/// over the half-open window `[period_start, period_end)`.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn generate_bill(
    billing_service: &mazbri_billing::BillingService,
    tenant_id: uuid::Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<uuid::Uuid, BillingError> {
    billing_service
        .generate_bill(tenant_id, period_start, period_end)
        .await
        .map_err(|error| match error {
            mazbri_billing::BillingError::Conflict(msg) => BillingError::Conflict(msg),
            mazbri_billing::BillingError::AccountNotFound(id) => BillingError::AccountNotFound(id),
            mazbri_billing::BillingError::InsufficientBalance { .. } => {
                BillingError::InsufficientBalance(error.to_string())
            }
            mazbri_billing::BillingError::Core(mazbri_core::CoreError::Validation(msg)) => {
                BillingError::Validation(msg)
            }
            other => {
                error!(
                    "Database error generating bill for {}: {}",
                    tenant_id, other
                );
                BillingError::Database
            }
        })
}

async fn load_snapshot_items_hybrid_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: uuid::Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<Vec<(String, i64, i64, Option<Decimal>, Decimal)>, BillingError> {
    let wm = load_rollup_watermark(&mut **tx, USAGE_HOURLY_ROLLUP_WATERMARK)
        .await
        .map_err(|e| {
            error!("Database error loading rollup watermark for bill snapshot: {e}");
            BillingError::Database
        })?;
    let split = split_hourly_window(period_start, period_end, wm);
    let mut merged: HashMap<String, (i64, i64, Option<Decimal>, Decimal)> = HashMap::new();
    let mut fold_rows = |rows: Vec<sqlx::postgres::PgRow>| {
        for row in rows {
            let endpoint: String = row.get("api_endpoint");
            let entry = merged
                .entry(endpoint)
                .or_insert((0, 0, None, Decimal::ZERO));
            entry.0 += row.get::<i64, _>("quantity");
            entry.1 += row.get::<i64, _>("total_units");
            if let Some(p) = row.get::<Option<Decimal>, _>("unit_price") {
                entry.2 = Some(entry.2.map_or(p, |cur| cur.min(p)));
            }
            entry.3 += row.get::<Decimal, _>("total");
        }
    };
    if let Some((rs, re)) = split.rollup_range {
        let rows = sqlx::query(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL)
            .bind(tenant_id)
            .bind(rs)
            .bind(re)
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| {
                error!("Database error listing customer bill rollup items: {e}");
                BillingError::Database
            })?;
        fold_rows(rows);
    }
    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "客户账单快照残差")
            .map_err(BillingError::Validation)?;
        let rows = sqlx::query(CUSTOMER_BILL_SNAPSHOT_USAGE_SQL)
            .bind(tenant_id)
            .bind(start)
            .bind(end)
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| {
                error!("Database error listing customer bill items: {e}");
                BillingError::Database
            })?;
        fold_rows(rows);
    }
    let mut ordered: Vec<(String, i64, i64, Option<Decimal>, Decimal)> = merged
        .into_iter()
        .map(|(ep, (q, u, p, t))| (ep, q, u, p, t))
        .collect();
    ordered.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
    Ok(ordered)
}

/// Idempotent single-transaction snapshot helper for customer `bill_items`.
///
/// [`generate_bill`] already writes `bills` and `bill_items` atomically in one transaction;
/// when `bill_items` are already present (or `total_calls == 0`), this helper preserves that
/// exact atomic snapshot. If invoked standalone on a bill row without items, it snapshots
/// `usage_hourly_rollup` (plus sub-hour `usage_records` residuals) inside a single transaction
/// over half-open `[period_start, period_end)`.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn snapshot_customer_bill_items(
    pool: &PgPool,
    bill_id: uuid::Uuid,
    tenant_id: uuid::Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(), BillingError> {
    snapshot_customer_bill_items_with_retention(
        pool,
        bill_id,
        tenant_id,
        period_start,
        period_end,
        DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
    )
    .await
}

/// 显式指定 `usage_records` 保留天数执行客户账单快照。
///
/// # Errors
///
/// 残差早于保留期下界返回 [`BillingError::Validation`]，底层依赖失败返回 [`BillingError::Database`]。
pub async fn snapshot_customer_bill_items_with_retention(
    pool: &PgPool,
    bill_id: uuid::Uuid,
    tenant_id: uuid::Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<(), BillingError> {
    if period_start >= period_end {
        return Err(BillingError::Validation(
            "Billing period start must be before end".to_string(),
        ));
    }
    let mut tx = pool.begin().await.map_err(|e| {
        error!(
            "Database error starting customer bill snapshot transaction: {}",
            e
        );
        BillingError::Database
    })?;

    let bill_meta =
        sqlx::query("SELECT total_calls FROM bills WHERE id = $1 AND tenant_id = $2 FOR UPDATE")
            .bind(bill_id)
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| {
                error!(
                    "Database error locking bill for snapshot {}: {}",
                    bill_id, e
                );
                BillingError::Database
            })?;
    let Some(bill_meta) = bill_meta else {
        return Err(BillingError::BillNotFound(bill_id));
    };
    let total_calls: i64 = bill_meta.get("total_calls");
    let has_items: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bill_items WHERE bill_id = $1)")
            .bind(bill_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| {
                error!("Database error checking existing bill items: {}", e);
                BillingError::Database
            })?;
    if has_items || total_calls == 0 {
        tx.commit().await.map_err(|e| {
            error!("Database error committing snapshot check: {}", e);
            BillingError::Database
        })?;
        return Ok(());
    }

    let ordered = load_snapshot_items_hybrid_in_tx(
        &mut tx,
        tenant_id,
        period_start,
        period_end,
        retention_days,
    )
    .await?;

    for (index, (api_endpoint, quantity, total_units, unit_price, total)) in
        ordered.into_iter().enumerate()
    {
        sqlx::query(
            "INSERT INTO bill_items (
                bill_id, item_key, description,
                quantity, total_units, unit_price, total, metadata
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(bill_id)
        .bind(format!("item-{}", index + 1))
        .bind(api_endpoint)
        .bind(quantity)
        .bind(total_units)
        .bind(unit_price.unwrap_or(Decimal::ZERO))
        .bind(total)
        .bind(serde_json::json!({ "source": "customer_usage" }))
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            error!("Database error inserting customer bill item: {}", e);
            BillingError::Database
        })?;
    }
    tx.commit().await.map_err(|e| {
        error!("Database error committing customer bill snapshot: {}", e);
        BillingError::Database
    })?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub(super) struct UpstreamBillItemDraft {
    pub(crate) supplier_code: String,
    pub(crate) supplier_name: String,
    pub(crate) channel_key: String,
    pub(crate) channel_code: String,
    pub(crate) channel_name: String,
    pub(crate) unit_price: Decimal,
    pub(crate) quantity: i64,
}
#[derive(Debug, Serialize)]
pub struct BillGenerationSummary {
    pub bill_id: uuid::Uuid,
    pub total_channels: usize,
    pub total_calls: i64,
    pub total_amount: Decimal,
}

#[derive(Debug, Serialize)]
pub struct ReconciliationAuditResult {
    pub discrepancy_id: uuid::Uuid,
    pub reconciliation_date: chrono::NaiveDate,
    pub scope_type: String,
    pub scope_id: String,
    pub billable_call_count: i64,
    pub upstream_preagg_call_count: i64,
    pub gateway_call_count: i64,
    /// analytics 拉取失败原因（`status = "error"` 时）。
    pub error: Option<String>,
    pub loss_ratio: Decimal,
    pub loss_ratio_threshold: Decimal,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct ReconciliationDiscrepancyListResponse {
    pub items: Vec<repo::ReconciliationDiscrepancyRow>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
    pub total_pages: u64,
}

#[derive(Debug, Serialize)]
pub struct BillingAdjustmentListResponse {
    pub items: Vec<repo::BillingAdjustmentRow>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
    pub total_pages: u64,
}

#[cfg(test)]
mod tests {
    use super::{CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL, CUSTOMER_BILL_SNAPSHOT_USAGE_SQL};

    #[test]
    fn snapshot_sql_uses_charged_predicate_and_half_open_window() {
        assert!(CUSTOMER_BILL_SNAPSHOT_USAGE_SQL.contains("charge_status = 'charged'"));
        assert!(CUSTOMER_BILL_SNAPSHOT_USAGE_SQL.contains("billable_amount > 0"));
        assert!(CUSTOMER_BILL_SNAPSHOT_USAGE_SQL.contains("recorded_at >= $2"));
        assert!(CUSTOMER_BILL_SNAPSHOT_USAGE_SQL.contains("recorded_at < $3"));
        assert!(!CUSTOMER_BILL_SNAPSHOT_USAGE_SQL.contains("recorded_at <="));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("FROM usage_hourly_rollup"));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("FROM usage_rollup_delta"));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("GROUP BY api_endpoint"));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("bucket_hour >= $2"));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("bucket_hour < $3"));
        assert!(CUSTOMER_BILL_SNAPSHOT_ROLLUP_SQL.contains("billable_call_count > 0"));
    }
}
