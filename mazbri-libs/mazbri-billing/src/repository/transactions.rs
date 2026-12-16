use super::PgBillingRepository;
use crate::metrics::DeductionRecorder;
use crate::rollup::{
    USAGE_HOURLY_ROLLUP_WATERMARK, ensure_usage_records_in_retention, floor_utc_hour,
    floor_utc_minute, load_rollup_watermark, minute_stats_shard, split_hourly_window,
};
use crate::service::UsageRecord;
use crate::types::{AdjustmentDirection, RecordUsageOutcome};
use chrono::{DateTime, NaiveDate, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::{Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

pub(crate) const BILL_USAGE_TOTALS_SQL: &str = "SELECT
    COUNT(*) as total_calls,
    COALESCE(SUM(request_size + response_size), 0)::BIGINT as total_data_bytes,
    COALESCE(SUM(billable_amount), 0) as base_amount
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0";

pub(crate) const BILL_USAGE_TOTALS_ROLLUP_SQL: &str = "SELECT
    COALESCE(SUM(billable_call_count), 0)::BIGINT as total_calls,
    COALESCE(SUM(request_bytes + response_bytes), 0)::BIGINT as total_data_bytes,
    COALESCE(SUM(revenue), 0) as base_amount
 FROM (
    SELECT billable_call_count, request_bytes, response_bytes, revenue
    FROM usage_hourly_rollup
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
    UNION ALL
    SELECT billable_call_count, request_bytes, response_bytes, revenue
    FROM usage_rollup_delta
    WHERE tenant_id = $1
      AND bucket_hour >= $2
      AND bucket_hour < $3
      AND billable_call_count > 0
 ) combined";

pub(crate) const BILL_SNAPSHOT_ITEMS_SQL: &str = "SELECT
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

pub(crate) const BILL_SNAPSHOT_ITEMS_ROLLUP_SQL: &str = "SELECT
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

struct LedgerEntry<'a> {
    tenant_id: Uuid,
    event_id: Option<Uuid>,
    entry_type: &'a str,
    amount: Decimal,
    direction: &'a str,
    balance_before: Decimal,
    balance_after: Decimal,
    description: Option<&'a str>,
}

fn validate_non_negative_debit_amount(amount: Decimal) -> Result<(), CoreError> {
    if amount < Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Debit amount must be non-negative, got {amount}"
        )));
    }
    Ok(())
}

fn validate_adjustment_amount_and_overdraft(
    amount: Decimal,
    direction: AdjustmentDirection,
    balance_before: Decimal,
    credit_limit: Decimal,
    allow_overdraft: bool,
) -> Result<Decimal, CoreError> {
    if amount <= Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Adjustment amount must be greater than zero, got {amount}"
        )));
    }
    let balance_after = match direction {
        AdjustmentDirection::Credit => balance_before + amount,
        AdjustmentDirection::Debit => {
            let after = balance_before - amount;
            if !allow_overdraft && after < -credit_limit {
                return Err(CoreError::Validation(format!(
                    "Insufficient balance for debit adjustment: balance_after {after} < -credit_limit (-{credit_limit})"
                )));
            }
            after
        }
    };
    Ok(balance_after)
}

async fn insert_ledger_entry(
    tx: &mut Transaction<'_, Postgres>,
    entry: LedgerEntry<'_>,
) -> Result<(), CoreError> {
    sqlx::query(
        r"
        INSERT INTO mazbri_billing.ledger_entries 
        (tenant_id, interaction_event_id, entry_type, amount, direction, balance_before, balance_after, description)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        ",
    )
    .bind(entry.tenant_id)
    .bind(entry.event_id)
    .bind(entry.entry_type)
    .bind(entry.amount)
    .bind(entry.direction)
    .bind(entry.balance_before)
    .bind(entry.balance_after)
    .bind(entry.description)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

pub(crate) async fn deduct_balance(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    amount: Decimal,
) -> Result<Decimal, CoreError> {
    validate_non_negative_debit_amount(amount)?;
    if amount.is_zero() {
        let balance: Option<Decimal> =
            sqlx::query_scalar("SELECT balance FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_optional(&*repo.pool)
                .await
                .map_err(PgBillingRepository::map_error)?;
        return balance.ok_or_else(|| CoreError::NotFound {
            resource: "tenant_account".to_string(),
            id: tenant_id.to_string(),
        });
    }
    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;
    let account_id: Uuid =
        sqlx::query_scalar("SELECT id FROM tenant_accounts WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PgBillingRepository::map_error)?
            .ok_or_else(|| CoreError::NotFound {
                resource: "tenant_account".to_string(),
                id: tenant_id.to_string(),
            })?;
    let (balance_before, new_balance) = debit_balance(&mut tx, tenant_id, amount).await?;
    let transaction_id = Uuid::now_v7();
    sqlx::query(
        r"INSERT INTO transactions
           (id, tenant_id, account_id, transaction_type, amount,
            balance_before, balance_after, status)
           VALUES ($1, $2, $3, 'charge', $4, $5, $6, 'completed')",
    )
    .bind(transaction_id)
    .bind(tenant_id)
    .bind(account_id)
    .bind(amount)
    .bind(balance_before)
    .bind(new_balance)
    .execute(&mut *tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    insert_ledger_entry(
        &mut tx,
        LedgerEntry {
            tenant_id,
            event_id: None,
            entry_type: "CHARGE",
            amount,
            direction: "DEBIT",
            balance_before,
            balance_after: new_balance,
            description: Some("Direct deduction"),
        },
    )
    .await?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(new_balance)
}

#[derive(Default)]
struct BillItemAccum {
    quantity: i64,
    total_units: i64,
    unit_price: Option<Decimal>,
    total: Decimal,
}

impl BillItemAccum {
    fn add_row(&mut self, row: &sqlx::postgres::PgRow) {
        self.quantity += row.get::<i64, _>("quantity");
        self.total_units += row.get::<i64, _>("total_units");
        if let Some(p) = row.get::<Option<Decimal>, _>("unit_price") {
            self.unit_price = Some(self.unit_price.map_or(p, |cur| cur.min(p)));
        }
        self.total += row.get::<Decimal, _>("total");
    }
}

/// 统计账期内已入账且正金额的调用数、数据量与基础费用（左闭右开 `[period_start, period_end)`）。
/// 整点覆盖段读取 `usage_hourly_rollup`，首尾 `<1h` 残差回读 `usage_records`。
async fn usage_totals(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<(i64, i64, Decimal), CoreError> {
    let wm = load_rollup_watermark(&mut **tx, USAGE_HOURLY_ROLLUP_WATERMARK)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let split = split_hourly_window(period_start, period_end, wm);

    let mut total_calls = 0i64;
    let mut total_data_bytes = 0i64;
    let mut base_amount = Decimal::ZERO;

    if let Some((rs, re)) = split.rollup_range {
        let row = sqlx::query(BILL_USAGE_TOTALS_ROLLUP_SQL)
            .bind(tenant_id)
            .bind(rs)
            .bind(re)
            .fetch_one(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)?;
        total_calls += row.get::<i64, _>("total_calls");
        total_data_bytes += row.get::<i64, _>("total_data_bytes");
        base_amount += row.get::<Decimal, _>("base_amount");
    }

    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "generate_bill_totals")
            .map_err(CoreError::Validation)?;
        let row = sqlx::query(BILL_USAGE_TOTALS_SQL)
            .bind(tenant_id)
            .bind(start)
            .bind(end)
            .fetch_one(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)?;
        total_calls += row.get::<i64, _>("total_calls");
        total_data_bytes += row.get::<i64, _>("total_data_bytes");
        base_amount += row.get::<Decimal, _>("base_amount");
    }

    Ok((total_calls, total_data_bytes, base_amount))
}

async fn snapshot_bill_items_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    bill_id: Uuid,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<(), CoreError> {
    let wm = load_rollup_watermark(&mut **tx, USAGE_HOURLY_ROLLUP_WATERMARK)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let split = split_hourly_window(period_start, period_end, wm);
    let mut merged: HashMap<String, BillItemAccum> = HashMap::new();

    if let Some((rs, re)) = split.rollup_range {
        let rows = sqlx::query(BILL_SNAPSHOT_ITEMS_ROLLUP_SQL)
            .bind(tenant_id)
            .bind(rs)
            .bind(re)
            .fetch_all(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)?;
        for row in rows {
            let endpoint: String = row.get("api_endpoint");
            merged.entry(endpoint).or_default().add_row(&row);
        }
    }

    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "generate_bill_items")
            .map_err(CoreError::Validation)?;
        let rows = sqlx::query(BILL_SNAPSHOT_ITEMS_SQL)
            .bind(tenant_id)
            .bind(start)
            .bind(end)
            .fetch_all(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)?;
        for row in rows {
            let endpoint: String = row.get("api_endpoint");
            merged.entry(endpoint).or_default().add_row(&row);
        }
    }

    let mut ordered: Vec<(String, BillItemAccum)> = merged.into_iter().collect();
    ordered.sort_by(|(ep_a, a), (ep_b, b)| b.total.cmp(&a.total).then_with(|| ep_a.cmp(ep_b)));

    sqlx::query("DELETE FROM bill_items WHERE bill_id = $1")
        .bind(bill_id)
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    for (index, (api_endpoint, acc)) in ordered.into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO bill_items (
                bill_id, item_key, description,
                quantity, total_units, unit_price, total, metadata
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(bill_id)
        .bind(format!("item-{}", index + 1))
        .bind(api_endpoint)
        .bind(acc.quantity)
        .bind(acc.total_units)
        .bind(acc.unit_price.unwrap_or(Decimal::ZERO))
        .bind(acc.total)
        .bind(serde_json::json!({ "source": "customer_usage" }))
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    }
    Ok(())
}

struct BillHeaderUpsert {
    existing_bill_id: Option<Uuid>,
    tenant_id: Uuid,
    account_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    total_calls: i64,
    total_data_bytes: i64,
    base_amount: Decimal,
}

async fn upsert_bill_header_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    params: &BillHeaderUpsert,
) -> Result<Uuid, CoreError> {
    if let Some(bill_id) = params.existing_bill_id {
        sqlx::query(
            "UPDATE bills
             SET account_id = $2,
                 total_calls = $3,
                 total_data_bytes = $4,
                 base_amount = $5,
                 discount_amount = 0,
                 tax_amount = 0,
                 total_amount = $6,
                 updated_at = NOW()
             WHERE id = $1",
        )
        .bind(bill_id)
        .bind(params.account_id)
        .bind(params.total_calls)
        .bind(params.total_data_bytes)
        .bind(params.base_amount)
        .bind(params.base_amount)
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
        Ok(bill_id)
    } else {
        sqlx::query_scalar(
            "INSERT INTO bills (
                tenant_id, account_id, bill_kind,
                billing_period_start, billing_period_end,
                total_calls, total_data_bytes,
                base_amount, discount_amount, tax_amount, total_amount,
                status
            ) VALUES ($1, $2, 'customer', $3, $4, $5, $6, $7, $8, $9, $10, 'pending')
            RETURNING id",
        )
        .bind(params.tenant_id)
        .bind(params.account_id)
        .bind(params.period_start)
        .bind(params.period_end)
        .bind(params.total_calls)
        .bind(params.total_data_bytes)
        .bind(params.base_amount)
        .bind(Decimal::ZERO)
        .bind(Decimal::ZERO)
        .bind(params.base_amount)
        .fetch_one(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)
    }
}

pub(crate) async fn generate_bill(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<Uuid, CoreError> {
    if period_start >= period_end {
        return Err(CoreError::Validation(
            "Billing period start must be before end".to_string(),
        ));
    }
    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;
    let existing_bill: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id, status FROM bills
         WHERE tenant_id = $1
           AND bill_kind = 'customer'
           AND billing_period_start = $2
           AND billing_period_end = $3
           AND status != 'cancelled'
         LIMIT 1
         FOR UPDATE",
    )
    .bind(tenant_id)
    .bind(period_start)
    .bind(period_end)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    if let Some((bill_id, ref status)) = existing_bill
        && matches!(status.as_str(), "paid" | "processing" | "overdue")
    {
        return Err(CoreError::Billing(format!(
            "Bill {bill_id} is in status '{status}' and cannot be regenerated"
        )));
    }
    let account_id: Uuid =
        sqlx::query_scalar("SELECT id FROM tenant_accounts WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PgBillingRepository::map_error)?
            .ok_or_else(|| CoreError::NotFound {
                resource: "tenant_account".to_string(),
                id: tenant_id.to_string(),
            })?;
    let retention_days = repo.usage_records_retention_days();
    let (total_calls, total_data_bytes, base_amount) =
        usage_totals(&mut tx, tenant_id, period_start, period_end, retention_days).await?;
    let bill_id = upsert_bill_header_in_tx(
        &mut tx,
        &BillHeaderUpsert {
            existing_bill_id: existing_bill.map(|(id, _)| id),
            tenant_id,
            account_id,
            period_start,
            period_end,
            total_calls,
            total_data_bytes,
            base_amount,
        },
    )
    .await?;
    snapshot_bill_items_in_tx(
        &mut tx,
        bill_id,
        tenant_id,
        period_start,
        period_end,
        retention_days,
    )
    .await?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(bill_id)
}

async fn current_balance_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
) -> Result<Decimal, CoreError> {
    let row = sqlx::query("SELECT balance FROM tenant_accounts WHERE tenant_id = $1")
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    Ok(row.map_or(Decimal::ZERO, |r| r.get("balance")))
}

/// 扣减余额（含非负硬校验与授信额度检查），返回 `(扣前, 扣后)`。
pub(crate) async fn debit_balance(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    amount: Decimal,
) -> Result<(Decimal, Decimal), CoreError> {
    validate_non_negative_debit_amount(amount)?;
    if amount.is_zero() {
        let balance: Option<Decimal> =
            sqlx::query_scalar("SELECT balance FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
        let balance = balance.ok_or_else(|| CoreError::NotFound {
            resource: "tenant_account".to_string(),
            id: tenant_id.to_string(),
        })?;
        return Ok((balance, balance));
    }
    let row = sqlx::query(
        "UPDATE tenant_accounts
         SET balance = balance - $1, updated_at = NOW()
         WHERE tenant_id = $2 AND balance + credit_limit >= $1
         RETURNING balance + $1 AS balance_before, balance AS balance_after",
    )
    .bind(amount)
    .bind(tenant_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    let Some(r) = row else {
        return Err(CoreError::Validation(format!(
            "Insufficient balance: required {amount}, tenant {tenant_id}"
        )));
    };
    Ok((r.get("balance_before"), r.get("balance_after")))
}

#[derive(Debug, Clone)]
pub(crate) struct DirectChargeItem {
    pub event_id: Uuid,
    pub request_id: String,
    pub tenant_id: Uuid,
    pub product_id: Option<String>,
    pub api_endpoint: String,
    pub http_method: String,
    pub response_status: i32,
    pub request_size: i64,
    pub response_size: i64,
    pub billing_service_duration_ms: i32,
    pub unit_price: Decimal,
    pub billable_units: i64,
    pub billable_amount: Decimal,
    pub billing_code: Option<i16>,
    pub trace_parent: Option<String>,
    pub fallback_enqueued_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub(crate) enum DirectChargeFallbackReason {
    AccountNotFound(Uuid),
    InsufficientBalance {
        required: Decimal,
        available: Decimal,
        account_id: Uuid,
    },
    Database {
        message: String,
        account_id: Option<Uuid>,
    },
}

impl DirectChargeFallbackReason {
    #[must_use]
    pub(crate) fn account_id(&self) -> Option<Uuid> {
        match self {
            Self::AccountNotFound(_) => None,
            Self::InsufficientBalance { account_id, .. } => Some(*account_id),
            Self::Database { account_id, .. } => *account_id,
        }
    }

    #[must_use]
    pub(crate) fn error_message(&self) -> String {
        match self {
            Self::AccountNotFound(tid) => format!("Account not found: {tid}"),
            Self::InsufficientBalance {
                required,
                available,
                ..
            } => format!("Insufficient balance: required {required}, available {available}"),
            Self::Database { message, .. } => message.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DirectChargeFallback {
    pub item: DirectChargeItem,
    pub reason: DirectChargeFallbackReason,
}

#[derive(Debug, Clone)]
pub(crate) struct DirectChargeProcessed {
    pub event_id: Uuid,
    pub usage_record_id: i64,
    pub transaction_id: Option<Uuid>,
    pub charged_amount: Decimal,
    pub balance_after: Decimal,
    pub newly_charged: bool,
    pub fallback_enqueued_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub(crate) struct DirectChargeBatchOutcome {
    pub processed: Vec<DirectChargeProcessed>,
    pub fallbacks: Vec<DirectChargeFallback>,
}

pub(crate) const DIRECT_CHARGE_LOCK_ACCOUNT_SQL: &str = "SELECT id, balance, credit_limit \
     FROM tenant_accounts WHERE tenant_id = $1 FOR NO KEY UPDATE";

pub(crate) const DIRECT_CHARGE_PREQUERY_USAGE_SQL: &str = "SELECT id, event_id, charge_status, \
     billable_amount \
     FROM usage_records \
     WHERE recorded_at >= $2 AND recorded_at <= $3 \
       AND event_id = ANY($1) \
       AND event_id IS NOT NULL";

pub(crate) const DIRECT_CHARGE_INSERT_USAGE_SQL: &str = r"INSERT INTO usage_records (
    tenant_id, api_endpoint, response_status,
    request_size, response_size, billing_service_duration_ms,
    unit_price, billable_amount, billable_units,
    product_id, billing_code, event_id, request_id,
    charge_status, charged_at, recorded_at
)
SELECT u.tenant_id, u.api_endpoint, u.response_status,
       u.request_size, u.response_size, u.billing_service_duration_ms,
       u.unit_price, u.billable_amount, u.billable_units,
       u.product_id, u.billing_code, u.event_id, u.request_id,
       'charged', NOW(), u.recorded_at
FROM UNNEST(
    $1::uuid[], $2::varchar[], $3::int4[],
    $4::bigint[], $5::bigint[], $6::int4[],
    $7::numeric[], $8::numeric[], $9::bigint[],
    $10::varchar[], $11::int2[], $12::uuid[], $13::varchar[],
    $14::timestamptz[]
) AS u(
    tenant_id, api_endpoint, response_status,
    request_size, response_size, billing_service_duration_ms,
    unit_price, billable_amount, billable_units,
    product_id, billing_code, event_id, request_id, recorded_at
)
ON CONFLICT (event_id, recorded_at) WHERE event_id IS NOT NULL DO NOTHING
RETURNING id, event_id, product_id, api_endpoint,
          request_size, response_size, billing_service_duration_ms,
          unit_price, billable_units, billable_amount, recorded_at";

pub(crate) const DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL: &str = r"UPDATE usage_records r
SET charge_status = 'charged', charged_at = NOW()
FROM UNNEST($1::bigint[], $2::timestamptz[]) AS u(rid, rec_at)
WHERE r.id = u.rid
  AND r.recorded_at = u.rec_at
  AND r.recorded_at >= $3
  AND r.recorded_at <= $4
  AND r.charge_status IS DISTINCT FROM 'charged'
RETURNING r.id, r.event_id, r.product_id, r.api_endpoint,
          r.request_size, r.response_size, r.billing_service_duration_ms,
          r.unit_price, r.billable_units, r.billable_amount, r.recorded_at";

#[derive(Debug, Clone, sqlx::FromRow)]
struct TransitionedUsageRow {
    id: i64,
    event_id: Option<Uuid>,
    product_id: Option<String>,
    api_endpoint: String,
    request_size: i64,
    response_size: i64,
    billing_service_duration_ms: i32,
    unit_price: Decimal,
    billable_units: i64,
    billable_amount: Decimal,
    recorded_at: DateTime<Utc>,
}

/// Deduplicate by `event_id`, group by ascending `tenant_id`, and sort each tenant group by
/// ascending `event_id` (eliminates cross-path unique index deadlocks and preserves `UUIDv7` order).
pub(crate) fn group_and_sort_direct_charge_items(
    items: &[DirectChargeItem],
) -> BTreeMap<Uuid, Vec<DirectChargeItem>> {
    let mut seen_events = HashSet::with_capacity(items.len());
    let mut by_tenant: BTreeMap<Uuid, Vec<DirectChargeItem>> = BTreeMap::new();
    for item in items {
        if !seen_events.insert(item.event_id) {
            continue;
        }
        by_tenant
            .entry(item.tenant_id)
            .or_default()
            .push(item.clone());
    }
    for group in by_tenant.values_mut() {
        group.sort_by_key(|item| item.event_id);
    }
    by_tenant
}

/// Shared single-transaction direct charge decision function used by Redpanda consumer,
/// `UsageOutboxWorker`, and synchronous `record_usage_and_charge`.
pub(crate) async fn direct_charge_tenant_groups_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    items: &[DirectChargeItem],
) -> Result<DirectChargeBatchOutcome, CoreError> {
    let mut outcome = DirectChargeBatchOutcome::default();
    if items.is_empty() {
        return Ok(outcome);
    }
    let mut minute_stats = MinuteStatsBatchDelta::default();
    let by_tenant = group_and_sort_direct_charge_items(items);
    for (tenant_id, group) in by_tenant {
        direct_charge_single_tenant_group_in_tx(
            tx,
            tenant_id,
            group,
            &mut outcome,
            &mut minute_stats,
        )
        .await?;
    }
    // Defer `billing_pipeline_minute_stats` upserts until all per-tenant `accounts` locks
    // and rollups have finished, then lock `(bucket_1m, shard)` rows in strict global
    // ascending order to prevent `shard <-> shard` and `account <-> shard` deadlocks.
    upsert_pipeline_minute_stats_batch_in_tx(tx, &minute_stats).await?;
    Ok(outcome)
}

struct ExistingUsageInfo {
    id: i64,
    charge_status: Option<String>,
    billable_amount: Decimal,
}

async fn prequery_existing_usage_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    event_ids: &[Uuid],
    min_ts: DateTime<Utc>,
    max_ts: DateTime<Utc>,
) -> Result<HashMap<Uuid, ExistingUsageInfo>, CoreError> {
    let rows = sqlx::query(DIRECT_CHARGE_PREQUERY_USAGE_SQL)
        .bind(event_ids)
        .bind(min_ts)
        .bind(max_ts)
        .fetch_all(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        if let Some(ev) = row.get::<Option<Uuid>, _>("event_id") {
            map.insert(
                ev,
                ExistingUsageInfo {
                    id: row.get("id"),
                    charge_status: row.get("charge_status"),
                    billable_amount: row.get("billable_amount"),
                },
            );
        }
    }
    Ok(map)
}

fn push_pending_fallbacks(
    outcome: &mut DirectChargeBatchOutcome,
    to_insert: Vec<(DirectChargeItem, DateTime<Utc>)>,
    to_update: Vec<(i64, DirectChargeItem, DateTime<Utc>, Decimal)>,
    reason: &DirectChargeFallbackReason,
) {
    for (item, _) in to_insert {
        outcome.fallbacks.push(DirectChargeFallback {
            item,
            reason: reason.clone(),
        });
    }
    for (_, item, _, _) in to_update {
        outcome.fallbacks.push(DirectChargeFallback {
            item,
            reason: reason.clone(),
        });
    }
}

struct TenantSavepointCharge {
    tenant_id: Uuid,
    account_id: Uuid,
    balance: Decimal,
    available: Decimal,
    fast_path: bool,
    to_insert: Vec<(DirectChargeItem, DateTime<Utc>)>,
    to_update: Vec<(i64, DirectChargeItem, DateTime<Utc>, Decimal)>,
    bounds: (DateTime<Utc>, DateTime<Utc>),
}

#[derive(Default)]
struct TenantMinuteStatsDelta {
    usage_by_min: BTreeMap<DateTime<Utc>, i64>,
    ledger_charge_count: usize,
}

#[derive(Default)]
struct MinuteStatsBatchDelta {
    usage_by_bucket_shard: BTreeMap<(DateTime<Utc>, i16), i64>,
    ledger_by_shard: BTreeMap<i16, i64>,
}

impl MinuteStatsBatchDelta {
    fn merge_tenant(&mut self, tenant_id: Uuid, delta: TenantMinuteStatsDelta) {
        let shard = minute_stats_shard(tenant_id);
        for (bucket_1m, count) in delta.usage_by_min {
            if count > 0 {
                let entry = self
                    .usage_by_bucket_shard
                    .entry((bucket_1m, shard))
                    .or_insert(0);
                *entry = entry.saturating_add(count);
            }
        }
        if delta.ledger_charge_count > 0 {
            let ledger_cnt = i64::try_from(delta.ledger_charge_count).unwrap_or(i64::MAX);
            let entry = self.ledger_by_shard.entry(shard).or_insert(0);
            *entry = entry.saturating_add(ledger_cnt);
        }
    }

    fn is_empty(&self) -> bool {
        self.usage_by_bucket_shard.is_empty() && self.ledger_by_shard.is_empty()
    }
}

enum SavepointChargeOutcome {
    Committed {
        processed: Vec<DirectChargeProcessed>,
        minute_stats: TenantMinuteStatsDelta,
    },
    InsufficientBalance {
        required: Decimal,
        already_charged: Vec<DirectChargeProcessed>,
    },
}

fn record_insufficient_balance_metrics(required: Decimal) {
    DeductionRecorder::new(required).record_insufficient();
    crate::metrics::BILLING_CHARGE_BATCH_TOTAL
        .with_label_values(&["insufficient"])
        .inc();
    crate::metrics::record_charge_failure(crate::metrics::ChargeFailureReason::InsufficientBalance);
}

async fn rollback_tenant_savepoint(tx: &mut Transaction<'_, Postgres>) -> Result<(), CoreError> {
    sqlx::raw_sql("ROLLBACK TO SAVEPOINT tenant_charge")
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    sqlx::raw_sql("RELEASE SAVEPOINT tenant_charge")
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

async fn run_tenant_savepoint_direct_charge(
    tx: &mut Transaction<'_, Postgres>,
    plan: TenantSavepointCharge,
    outcome: &mut DirectChargeBatchOutcome,
    batch_minute_stats: &mut MinuteStatsBatchDelta,
) -> Result<(), CoreError> {
    sqlx::raw_sql("SAVEPOINT tenant_charge")
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;

    match execute_tenant_direct_charge_savepoint(tx, &plan).await {
        Ok(SavepointChargeOutcome::Committed {
            processed,
            minute_stats,
        }) => {
            sqlx::raw_sql("RELEASE SAVEPOINT tenant_charge")
                .execute(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
            outcome.processed.extend(processed);
            batch_minute_stats.merge_tenant(plan.tenant_id, minute_stats);
        }
        Ok(SavepointChargeOutcome::InsufficientBalance {
            required,
            already_charged,
        }) => {
            rollback_tenant_savepoint(tx).await?;
            record_insufficient_balance_metrics(required);
            let already_ids: HashSet<Uuid> = already_charged.iter().map(|p| p.event_id).collect();
            outcome.processed.extend(already_charged);
            let reason = DirectChargeFallbackReason::InsufficientBalance {
                required,
                available: plan.available,
                account_id: plan.account_id,
            };
            let remaining_insert: Vec<_> = plan
                .to_insert
                .into_iter()
                .filter(|(i, _)| !already_ids.contains(&i.event_id))
                .collect();
            let remaining_update: Vec<_> = plan
                .to_update
                .into_iter()
                .filter(|(_, i, _, _)| !already_ids.contains(&i.event_id))
                .collect();
            push_pending_fallbacks(outcome, remaining_insert, remaining_update, &reason);
        }
        Err(err) => {
            rollback_tenant_savepoint(tx).await?;
            crate::metrics::BILLING_CHARGE_BATCH_TOTAL
                .with_label_values(&["failed"])
                .inc();
            crate::metrics::record_charge_failure(crate::metrics::ChargeFailureReason::Database);
            let reason = DirectChargeFallbackReason::Database {
                message: err.to_string(),
                account_id: Some(plan.account_id),
            };
            push_pending_fallbacks(outcome, plan.to_insert, plan.to_update, &reason);
        }
    }
    Ok(())
}

struct SlowPathContext {
    tenant_id: Uuid,
    account_id: Uuid,
    balance: Decimal,
    available: Decimal,
    bounds: (DateTime<Utc>, DateTime<Utc>),
}

async fn direct_charge_slow_path_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    ctx: SlowPathContext,
    group: Vec<DirectChargeItem>,
    recorded_ats: Vec<DateTime<Utc>>,
    outcome: &mut DirectChargeBatchOutcome,
    batch_minute_stats: &mut MinuteStatsBatchDelta,
) -> Result<(), CoreError> {
    let event_ids: Vec<Uuid> = group.iter().map(|i| i.event_id).collect();
    let existing =
        prequery_existing_usage_in_tx(tx, &event_ids, ctx.bounds.0, ctx.bounds.1).await?;
    let mut to_insert: Vec<(DirectChargeItem, DateTime<Utc>)> = Vec::new();
    let mut to_update: Vec<(i64, DirectChargeItem, DateTime<Utc>, Decimal)> = Vec::new();

    for (item, rec_at) in group.into_iter().zip(recorded_ats) {
        if let Some(ex) = existing.get(&item.event_id) {
            if ex.charge_status.as_deref() == Some("charged") {
                outcome.processed.push(DirectChargeProcessed {
                    event_id: item.event_id,
                    usage_record_id: ex.id,
                    transaction_id: None,
                    charged_amount: ex.billable_amount,
                    balance_after: ctx.balance,
                    newly_charged: false,
                    fallback_enqueued_at: item.fallback_enqueued_at,
                });
            } else {
                to_update.push((ex.id, item, rec_at, ex.billable_amount));
            }
        } else {
            to_insert.push((item, rec_at));
        }
    }

    if to_insert.is_empty() && to_update.is_empty() {
        return Ok(());
    }

    let requested_total: Decimal = to_insert
        .iter()
        .filter(|(i, _)| i.billable_amount > Decimal::ZERO)
        .map(|(i, _)| i.billable_amount)
        .chain(
            to_update
                .iter()
                .filter(|(_, _, _, amt)| *amt > Decimal::ZERO)
                .map(|(_, _, _, amt)| *amt),
        )
        .sum();
    if requested_total > Decimal::ZERO && ctx.available < requested_total {
        record_insufficient_balance_metrics(requested_total);
        let reason = DirectChargeFallbackReason::InsufficientBalance {
            required: requested_total,
            available: ctx.available,
            account_id: ctx.account_id,
        };
        push_pending_fallbacks(outcome, to_insert, to_update, &reason);
        return Ok(());
    }

    run_tenant_savepoint_direct_charge(
        tx,
        TenantSavepointCharge {
            tenant_id: ctx.tenant_id,
            account_id: ctx.account_id,
            balance: ctx.balance,
            available: ctx.available,
            fast_path: false,
            to_insert,
            to_update,
            bounds: ctx.bounds,
        },
        outcome,
        batch_minute_stats,
    )
    .await
}

async fn direct_charge_single_tenant_group_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    group: Vec<DirectChargeItem>,
    outcome: &mut DirectChargeBatchOutcome,
    batch_minute_stats: &mut MinuteStatsBatchDelta,
) -> Result<(), CoreError> {
    let account_row = sqlx::query(DIRECT_CHARGE_LOCK_ACCOUNT_SQL)
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let Some(account_row) = account_row else {
        crate::metrics::BILLING_CHARGE_BATCH_TOTAL
            .with_label_values(&["failed"])
            .inc();
        crate::metrics::record_charge_failure(crate::metrics::ChargeFailureReason::AccountNotFound);
        for item in group {
            outcome.fallbacks.push(DirectChargeFallback {
                item,
                reason: DirectChargeFallbackReason::AccountNotFound(tenant_id),
            });
        }
        return Ok(());
    };
    let account_id: Uuid = account_row.get("id");
    let balance: Decimal = account_row.get("balance");
    let credit_limit: Decimal = account_row.get("credit_limit");
    let available = balance + credit_limit;

    let recorded_ats: Vec<DateTime<Utc>> = group
        .iter()
        .map(|i| super::queries::deterministic_recorded_at(i.event_id))
        .collect();
    let min_ts = *recorded_ats.iter().min().expect("non-empty group");
    let max_ts = *recorded_ats.iter().max().expect("non-empty group");
    let raw_group_total: Decimal = group
        .iter()
        .filter(|i| i.billable_amount > Decimal::ZERO)
        .map(|i| i.billable_amount)
        .sum();

    if raw_group_total <= Decimal::ZERO || available >= raw_group_total {
        let to_insert: Vec<(DirectChargeItem, DateTime<Utc>)> =
            group.into_iter().zip(recorded_ats).collect();
        return run_tenant_savepoint_direct_charge(
            tx,
            TenantSavepointCharge {
                tenant_id,
                account_id,
                balance,
                available,
                fast_path: true,
                to_insert,
                to_update: Vec::new(),
                bounds: (min_ts, max_ts),
            },
            outcome,
            batch_minute_stats,
        )
        .await;
    }

    direct_charge_slow_path_in_tx(
        tx,
        SlowPathContext {
            tenant_id,
            account_id,
            balance,
            available,
            bounds: (min_ts, max_ts),
        },
        group,
        recorded_ats,
        outcome,
        batch_minute_stats,
    )
    .await
}

async fn insert_direct_usage_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    to_insert: &[(DirectChargeItem, DateTime<Utc>)],
) -> Result<Vec<TransitionedUsageRow>, CoreError> {
    if to_insert.is_empty() {
        return Ok(Vec::new());
    }
    let n = to_insert.len();
    let mut tenant_ids = Vec::with_capacity(n);
    let mut api_endpoints = Vec::with_capacity(n);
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
    let mut recorded_ats = Vec::with_capacity(n);

    for (item, rec_at) in to_insert {
        tenant_ids.push(item.tenant_id);
        api_endpoints.push(item.api_endpoint.as_str());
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
        recorded_ats.push(*rec_at);
    }

    sqlx::query_as(DIRECT_CHARGE_INSERT_USAGE_SQL)
        .bind(&tenant_ids)
        .bind(&api_endpoints)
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
        .bind(&recorded_ats)
        .fetch_all(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)
}

#[derive(Default)]
struct HourlyRollupDelta {
    usage_total_count: i64,
    charged_total_count: i64,
    billable_call_count: i64,
    billable_units: i64,
    request_bytes: i64,
    response_bytes: i64,
    duration_ms: i64,
    revenue: Decimal,
    min_unit_price: Option<Decimal>,
}

impl HourlyRollupDelta {
    fn accumulate(&mut self, row: &TransitionedUsageRow, is_newly_inserted: bool) {
        if is_newly_inserted {
            self.usage_total_count += 1;
        }
        self.charged_total_count += 1;
        if row.billable_amount > Decimal::ZERO {
            self.billable_call_count += 1;
            self.billable_units += row.billable_units;
            self.request_bytes += row.request_size;
            self.response_bytes += row.response_size;
            self.duration_ms += i64::from(row.billing_service_duration_ms);
            self.revenue += row.billable_amount;
            self.min_unit_price = Some(
                self.min_unit_price
                    .map_or(row.unit_price, |cur| cur.min(row.unit_price)),
            );
        }
    }
}

async fn upsert_usage_hourly_rollup_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    newly_inserted_rows: &[TransitionedUsageRow],
    updated_existing_rows: &[TransitionedUsageRow],
) -> Result<(), CoreError> {
    if newly_inserted_rows.is_empty() && updated_existing_rows.is_empty() {
        return Ok(());
    }
    let mut by_key: BTreeMap<(DateTime<Utc>, &str, &str), HourlyRollupDelta> = BTreeMap::new();
    for row in newly_inserted_rows {
        let key = (
            floor_utc_hour(row.recorded_at),
            row.product_id.as_deref().unwrap_or(""),
            row.api_endpoint.as_str(),
        );
        by_key.entry(key).or_default().accumulate(row, true);
    }
    for row in updated_existing_rows {
        let key = (
            floor_utc_hour(row.recorded_at),
            row.product_id.as_deref().unwrap_or(""),
            row.api_endpoint.as_str(),
        );
        by_key.entry(key).or_default().accumulate(row, false);
    }

    let n = by_key.len();
    let mut bucket_hours = Vec::with_capacity(n);
    let mut product_ids = Vec::with_capacity(n);
    let mut api_endpoints = Vec::with_capacity(n);
    let mut usage_totals = Vec::with_capacity(n);
    let mut charged_totals = Vec::with_capacity(n);
    let mut billable_calls = Vec::with_capacity(n);
    let mut billable_units = Vec::with_capacity(n);
    let mut request_bytes = Vec::with_capacity(n);
    let mut response_bytes = Vec::with_capacity(n);
    let mut duration_ms = Vec::with_capacity(n);
    let mut revenues = Vec::with_capacity(n);
    let mut min_prices = Vec::with_capacity(n);

    for ((bucket_hour, product_id, api_endpoint), d) in by_key {
        bucket_hours.push(bucket_hour);
        product_ids.push(product_id);
        api_endpoints.push(api_endpoint);
        usage_totals.push(d.usage_total_count);
        charged_totals.push(d.charged_total_count);
        billable_calls.push(d.billable_call_count);
        billable_units.push(d.billable_units);
        request_bytes.push(d.request_bytes);
        response_bytes.push(d.response_bytes);
        duration_ms.push(d.duration_ms);
        revenues.push(d.revenue);
        min_prices.push(d.min_unit_price);
    }

    sqlx::query(
        r"INSERT INTO mazbri_billing.usage_rollup_delta (
            bucket_hour, tenant_id, product_id, api_endpoint,
            usage_total_count, charged_total_count, billable_call_count, billable_units,
            request_bytes, response_bytes, duration_ms, revenue, min_unit_price
        )
        SELECT u.bucket_hour, $1, u.product_id, u.api_endpoint,
               u.usage_total, u.charged_total, u.billable_calls, u.units,
               u.req_bytes, u.resp_bytes, u.dur_ms, u.rev, u.min_price
        FROM UNNEST(
            $2::timestamptz[], $3::varchar[], $4::varchar[],
            $5::bigint[], $6::bigint[], $7::bigint[], $8::bigint[],
            $9::bigint[], $10::bigint[], $11::bigint[], $12::numeric[], $13::numeric[]
        ) AS u(
            bucket_hour, product_id, api_endpoint,
            usage_total, charged_total, billable_calls, units,
            req_bytes, resp_bytes, dur_ms, rev, min_price
        )",
    )
    .bind(tenant_id)
    .bind(&bucket_hours)
    .bind(&product_ids)
    .bind(&api_endpoints)
    .bind(&usage_totals)
    .bind(&charged_totals)
    .bind(&billable_calls)
    .bind(&billable_units)
    .bind(&request_bytes)
    .bind(&response_bytes)
    .bind(&duration_ms)
    .bind(&revenues)
    .bind(&min_prices)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

async fn upsert_daily_revenue_cost_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    positive_rows: &[&TransitionedUsageRow],
) -> Result<(), CoreError> {
    if positive_rows.is_empty() {
        return Ok(());
    }
    let mut by_key: BTreeMap<(NaiveDate, &str), Decimal> = BTreeMap::new();
    for row in positive_rows {
        let day = (row.recorded_at + chrono::Duration::hours(8)).date_naive();
        let product_id = row.product_id.as_deref().unwrap_or("");
        *by_key.entry((day, product_id)).or_insert(Decimal::ZERO) += row.billable_amount;
    }

    let n = by_key.len();
    let mut days = Vec::with_capacity(n);
    let mut product_ids = Vec::with_capacity(n);
    let mut revenues = Vec::with_capacity(n);
    for ((day, product_id), rev) in by_key {
        days.push(day);
        product_ids.push(product_id);
        revenues.push(rev);
    }

    sqlx::query(
        r"INSERT INTO mazbri_billing.daily_revenue_cost_delta
            (day, tenant_id, product_id, revenue)
        SELECT u.day, $1, u.product_id, u.rev
        FROM UNNEST($2::date[], $3::varchar[], $4::numeric[]) AS u(day, product_id, rev)",
    )
    .bind(tenant_id)
    .bind(&days)
    .bind(&product_ids)
    .bind(&revenues)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

async fn upsert_pipeline_minute_stats_batch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    deltas: &MinuteStatsBatchDelta,
) -> Result<(), CoreError> {
    if deltas.is_empty() {
        return Ok(());
    }
    let u_len = deltas.usage_by_bucket_shard.len();
    let mut usage_buckets = Vec::with_capacity(u_len);
    let mut usage_shards = Vec::with_capacity(u_len);
    let mut usage_counts = Vec::with_capacity(u_len);
    for (&(bucket_1m, shard), &cnt) in &deltas.usage_by_bucket_shard {
        usage_buckets.push(bucket_1m);
        usage_shards.push(shard);
        usage_counts.push(cnt);
    }

    let l_len = deltas.ledger_by_shard.len();
    let mut ledger_shards = Vec::with_capacity(l_len);
    let mut ledger_counts = Vec::with_capacity(l_len);
    for (&shard, &cnt) in &deltas.ledger_by_shard {
        ledger_shards.push(shard);
        ledger_counts.push(cnt);
    }

    sqlx::query(
        r"WITH deltas AS (
            SELECT u.bucket_1m, u.shard, u.usage_cnt, 0::bigint AS ledger_cnt
            FROM UNNEST($1::timestamptz[], $2::smallint[], $3::bigint[]) AS u(bucket_1m, shard, usage_cnt)
            UNION ALL
            SELECT date_trunc('minute', NOW()) AS bucket_1m, l.shard, 0::bigint AS usage_cnt, l.ledger_cnt
            FROM UNNEST($4::smallint[], $5::bigint[]) AS l(shard, ledger_cnt)
        ),
        merged AS MATERIALIZED (
            SELECT bucket_1m, shard, SUM(usage_cnt)::bigint AS usage_cnt, SUM(ledger_cnt)::bigint AS ledger_cnt
            FROM deltas
            GROUP BY bucket_1m, shard
            ORDER BY bucket_1m ASC, shard ASC
        )
        INSERT INTO mazbri_billing.billing_pipeline_minute_stats
            (bucket_1m, shard, usage_count, ledger_charge_count)
        SELECT bucket_1m, shard, usage_cnt, ledger_cnt
        FROM merged
        ON CONFLICT (bucket_1m, shard) DO UPDATE SET
            usage_count = billing_pipeline_minute_stats.usage_count + EXCLUDED.usage_count,
            ledger_charge_count = billing_pipeline_minute_stats.ledger_charge_count + EXCLUDED.ledger_charge_count",
    )
    .bind(&usage_buckets)
    .bind(&usage_shards)
    .bind(&usage_counts)
    .bind(&ledger_shards)
    .bind(&ledger_counts)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

async fn resolve_fast_path_conflicts_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    plan: &TenantSavepointCharge,
    inserted_ids: &HashSet<Uuid>,
) -> Result<(Vec<DirectChargeProcessed>, Vec<(i64, DateTime<Utc>)>), CoreError> {
    let missing: Vec<&(DirectChargeItem, DateTime<Utc>)> = plan
        .to_insert
        .iter()
        .filter(|(item, _)| !inserted_ids.contains(&item.event_id))
        .collect();
    if missing.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let missing_ids: Vec<Uuid> = missing.iter().map(|(i, _)| i.event_id).collect();
    let existing =
        prequery_existing_usage_in_tx(tx, &missing_ids, plan.bounds.0, plan.bounds.1).await?;
    let mut already_charged = Vec::new();
    let mut extra_updates = Vec::new();
    for (item, rec_at) in missing {
        if let Some(ex) = existing.get(&item.event_id) {
            if ex.charge_status.as_deref() == Some("charged") {
                already_charged.push(DirectChargeProcessed {
                    event_id: item.event_id,
                    usage_record_id: ex.id,
                    transaction_id: None,
                    charged_amount: ex.billable_amount,
                    balance_after: plan.balance,
                    newly_charged: false,
                    fallback_enqueued_at: item.fallback_enqueued_at,
                });
            } else {
                extra_updates.push((ex.id, *rec_at));
            }
        }
    }
    Ok((already_charged, extra_updates))
}

async fn debit_and_record_batch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    plan: &TenantSavepointCharge,
    actual_total: Decimal,
    positive_rows: &[&TransitionedUsageRow],
) -> Result<(Option<Uuid>, Decimal), CoreError> {
    if actual_total <= Decimal::ZERO {
        return Ok((None, plan.balance));
    }
    let (balance_before_batch, balance_after_final) =
        debit_balance(tx, plan.tenant_id, actual_total).await?;
    let tx_id = insert_batch_charge_rows(
        tx,
        plan.tenant_id,
        plan.account_id,
        balance_before_batch,
        balance_after_final,
        positive_rows,
    )
    .await?;
    let recorder = DeductionRecorder::new(actual_total);
    for _ in 0..positive_rows.len() {
        recorder.record_success();
    }
    crate::metrics::BILLING_CHARGE_BATCH_TOTAL
        .with_label_values(&["success"])
        .inc();
    crate::metrics::BILLING_CHARGE_BATCH_ITEMS
        .with_label_values(&["success"])
        .inc_by(mazbri_core::num::usize_to_f64(positive_rows.len()));
    Ok((tx_id, balance_after_final))
}

fn build_processed_direct_charges(
    plan: &TenantSavepointCharge,
    mut processed: Vec<DirectChargeProcessed>,
    transitioned_rows: &[&TransitionedUsageRow],
    batch_tx_id: Option<Uuid>,
    final_balance: Decimal,
) -> Vec<DirectChargeProcessed> {
    let fallback_ts_by_event: HashMap<Uuid, DateTime<Utc>> = plan
        .to_insert
        .iter()
        .map(|(i, _)| (i.event_id, i.fallback_enqueued_at))
        .chain(
            plan.to_update
                .iter()
                .map(|(_, i, _, _)| (i.event_id, i.fallback_enqueued_at)),
        )
        .collect();

    processed.reserve(transitioned_rows.len());
    for row in transitioned_rows {
        let Some(event_id) = row.event_id else {
            continue;
        };
        let fallback_enqueued_at = fallback_ts_by_event
            .get(&event_id)
            .copied()
            .unwrap_or(row.recorded_at);
        processed.push(DirectChargeProcessed {
            event_id,
            usage_record_id: row.id,
            transaction_id: (row.billable_amount > Decimal::ZERO)
                .then_some(batch_tx_id)
                .flatten(),
            charged_amount: row.billable_amount,
            balance_after: final_balance,
            newly_charged: row.billable_amount > Decimal::ZERO,
            fallback_enqueued_at,
        });
    }
    processed
}

async fn execute_tenant_direct_charge_savepoint(
    tx: &mut Transaction<'_, Postgres>,
    plan: &TenantSavepointCharge,
) -> Result<SavepointChargeOutcome, CoreError> {
    let newly_inserted_rows = insert_direct_usage_rows_in_tx(tx, &plan.to_insert).await?;

    let mut already_charged = Vec::new();
    let mut update_pairs: Vec<(i64, DateTime<Utc>)> = plan
        .to_update
        .iter()
        .map(|(rid, _, ts, _)| (*rid, *ts))
        .collect();

    if plan.fast_path && newly_inserted_rows.len() < plan.to_insert.len() {
        let inserted_ids: HashSet<Uuid> = newly_inserted_rows
            .iter()
            .filter_map(|r| r.event_id)
            .collect();
        let (charged_dups, extra_updates) =
            resolve_fast_path_conflicts_in_tx(tx, plan, &inserted_ids).await?;
        already_charged = charged_dups;
        update_pairs.extend(extra_updates);
    }

    let updated_existing_rows: Vec<TransitionedUsageRow> = if update_pairs.is_empty() {
        Vec::new()
    } else {
        let rids: Vec<i64> = update_pairs.iter().map(|(rid, _)| *rid).collect();
        let rec_ats: Vec<DateTime<Utc>> = update_pairs.iter().map(|(_, ts)| *ts).collect();
        sqlx::query_as(DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL)
            .bind(&rids)
            .bind(&rec_ats)
            .bind(plan.bounds.0)
            .bind(plan.bounds.1)
            .fetch_all(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)?
    };

    let mut transitioned_rows: Vec<&TransitionedUsageRow> =
        Vec::with_capacity(newly_inserted_rows.len() + updated_existing_rows.len());
    transitioned_rows.extend(newly_inserted_rows.iter());
    transitioned_rows.extend(updated_existing_rows.iter());
    transitioned_rows.sort_by_key(|r| r.event_id);

    let positive_rows: Vec<&TransitionedUsageRow> = transitioned_rows
        .iter()
        .copied()
        .filter(|r| r.billable_amount > Decimal::ZERO)
        .collect();
    let actual_total: Decimal = positive_rows.iter().map(|r| r.billable_amount).sum();

    if actual_total > Decimal::ZERO && plan.available < actual_total {
        return Ok(SavepointChargeOutcome::InsufficientBalance {
            required: actual_total,
            already_charged,
        });
    }

    let (batch_tx_id, final_balance) =
        debit_and_record_batch_in_tx(tx, plan, actual_total, &positive_rows).await?;

    upsert_usage_hourly_rollup_in_tx(
        tx,
        plan.tenant_id,
        &newly_inserted_rows,
        &updated_existing_rows,
    )
    .await?;
    upsert_daily_revenue_cost_in_tx(tx, plan.tenant_id, &positive_rows).await?;

    let mut usage_by_min: BTreeMap<DateTime<Utc>, i64> = BTreeMap::new();
    for row in &newly_inserted_rows {
        *usage_by_min
            .entry(floor_utc_minute(row.recorded_at))
            .or_insert(0) += 1;
    }
    let minute_stats = TenantMinuteStatsDelta {
        usage_by_min,
        ledger_charge_count: positive_rows.len(),
    };

    Ok(SavepointChargeOutcome::Committed {
        processed: build_processed_direct_charges(
            plan,
            already_charged,
            &transitioned_rows,
            batch_tx_id,
            final_balance,
        ),
        minute_stats,
    })
}

pub(crate) async fn record_usage_and_charge(
    repo: &PgBillingRepository,
    record: &UsageRecord,
) -> Result<RecordUsageOutcome, CoreError> {
    let event_id = record
        .event_id
        .filter(|id| !id.is_nil())
        .ok_or_else(|| CoreError::Validation("event_id must be a valid non-nil UUID".into()))?;
    validate_non_negative_debit_amount(record.billing_result.amount)?;
    let units = i64::try_from(record.billing_result.units).map_err(|e| {
        CoreError::Validation(format!(
            "Billing units {} exceeds maximum representable value: {}",
            record.billing_result.units, e
        ))
    })?;
    let amount = record.billing_result.amount;
    let item = DirectChargeItem {
        event_id,
        request_id: event_id.to_string(),
        tenant_id: record.tenant_id,
        product_id: record.product_id.clone(),
        api_endpoint: record.api_endpoint.clone(),
        http_method: String::new(),
        response_status: i32::from(record.response_status),
        request_size: record.request_size,
        response_size: record.response_size,
        billing_service_duration_ms: record.billing_service_duration_ms,
        unit_price: record.billing_result.unit_price,
        billable_units: units,
        billable_amount: amount,
        billing_code: record.billing_code,
        trace_parent: None,
        fallback_enqueued_at: Utc::now(),
    };

    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;
    let outcome = direct_charge_tenant_groups_in_tx(&mut tx, &[item]).await?;

    if let Some(fallback) = outcome.fallbacks.into_iter().next() {
        return Err(match fallback.reason {
            DirectChargeFallbackReason::AccountNotFound(tid) => CoreError::NotFound {
                resource: "tenant_account".to_string(),
                id: tid.to_string(),
            },
            DirectChargeFallbackReason::InsufficientBalance {
                required,
                available,
                ..
            } => CoreError::Validation(format!(
                "Insufficient balance: required {required}, available {available}"
            )),
            DirectChargeFallbackReason::Database { message, .. } => CoreError::Internal(message),
        });
    }

    let processed = if let Some(p) = outcome.processed.into_iter().next() {
        p
    } else {
        let recorded_at = super::queries::deterministic_recorded_at(event_id);
        let existing = sqlx::query(
            "SELECT id, billable_amount
             FROM usage_records
             WHERE event_id = $1 AND recorded_at = $2",
        )
        .bind(event_id)
        .bind(recorded_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
        let bal = current_balance_in_tx(&mut tx, record.tenant_id).await?;
        DirectChargeProcessed {
            event_id,
            usage_record_id: existing.get("id"),
            transaction_id: None,
            charged_amount: existing.get("billable_amount"),
            balance_after: bal,
            newly_charged: false,
            fallback_enqueued_at: Utc::now(),
        }
    };

    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    if processed.newly_charged {
        crate::metrics::record_charge_lag_for_event(
            processed.event_id,
            processed.fallback_enqueued_at,
        );
    }
    if amount.is_zero() {
        return Ok(RecordUsageOutcome::NoCharge {
            usage_record_id: processed.usage_record_id,
        });
    }
    Ok(RecordUsageOutcome::SyncCharged {
        usage_record_id: processed.usage_record_id,
        charge_id: processed.transaction_id,
        charged: processed.charged_amount,
        new_balance: processed.balance_after,
    })
}

/// Single per-batch ledger entry (1:1 with batch `transactions` row, `product_id = NULL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlannedBatchLedgerRow {
    pub item_count: i32,
    pub amount: Decimal,
    pub balance_before: Decimal,
    pub balance_after: Decimal,
}

/// Aggregate all positive charges in a tenant micro-batch into one `CHARGE` ledger entry.
pub(crate) fn plan_microbatch_ledger_rows(
    balance_before_batch: Decimal,
    items: &[(&str, Decimal)],
) -> (Option<PlannedBatchLedgerRow>, Decimal) {
    let mut item_count = 0i32;
    let mut total_amount = Decimal::ZERO;
    for &(_product_id, amount) in items {
        if amount <= Decimal::ZERO {
            continue;
        }
        item_count = item_count.saturating_add(1);
        total_amount += amount;
    }
    if item_count == 0 {
        return (None, balance_before_batch);
    }
    let balance_after = balance_before_batch - total_amount;
    (
        Some(PlannedBatchLedgerRow {
            item_count,
            amount: total_amount,
            balance_before: balance_before_batch,
            balance_after,
        }),
        balance_after,
    )
}

/// Inserts 1 batch-level `transactions` row + 1 matching `ledger_entries` `CHARGE` row (`product_id = NULL`).
async fn insert_batch_charge_rows(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    account_id: Uuid,
    balance_before_batch: Decimal,
    balance_after_final: Decimal,
    positive_rows: &[&TransitionedUsageRow],
) -> Result<Option<Uuid>, CoreError> {
    let Some(first) = positive_rows.first() else {
        return Ok(None);
    };
    let product_amounts: Vec<(&str, Decimal)> = positive_rows
        .iter()
        .map(|row| (row.product_id.as_deref().unwrap_or(""), row.billable_amount))
        .collect();
    let (maybe_row, cursor) = plan_microbatch_ledger_rows(balance_before_batch, &product_amounts);
    if cursor != balance_after_final {
        return Err(CoreError::Validation(format!(
            "batch balance cursor mismatch: cursor {cursor} != db {balance_after_final}"
        )));
    }
    let Some(ledger_row) = maybe_row else {
        return Ok(None);
    };

    let batch_tx_id = Uuid::now_v7();
    let batch_desc = format!("Batch charge ({} items)", positive_rows.len());
    let batch_ref_id = first.id.to_string();

    sqlx::query(
        r"INSERT INTO transactions
           (id, tenant_id, account_id, transaction_type, amount,
            balance_before, balance_after, reference_type, reference_id,
            description, status)
           VALUES ($1, $2, $3, 'charge', $4, $5, $6, 'usage_batch', $7, $8, 'completed')",
    )
    .bind(batch_tx_id)
    .bind(tenant_id)
    .bind(account_id)
    .bind(ledger_row.amount)
    .bind(balance_before_batch)
    .bind(balance_after_final)
    .bind(&batch_ref_id)
    .bind(&batch_desc)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    sqlx::query(
        r"INSERT INTO mazbri_billing.ledger_entries
           (tenant_id, interaction_event_id, transaction_id, product_id, item_count,
            entry_type, amount, direction, balance_before, balance_after, description)
           VALUES ($1, NULL, $2, NULL, $3, 'CHARGE', $4, 'DEBIT', $5, $6, NULL)",
    )
    .bind(tenant_id)
    .bind(batch_tx_id)
    .bind(ledger_row.item_count)
    .bind(ledger_row.amount)
    .bind(ledger_row.balance_before)
    .bind(ledger_row.balance_after)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    Ok(Some(batch_tx_id))
}

pub(crate) async fn create_adjustment(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    amount: Decimal,
    direction: AdjustmentDirection,
    allow_overdraft: bool,
    description: &str,
) -> Result<Uuid, CoreError> {
    if amount <= Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Adjustment amount must be greater than zero, got {amount}"
        )));
    }
    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;
    let row = sqlx::query(
        "SELECT id, balance, credit_limit FROM tenant_accounts WHERE tenant_id = $1 FOR NO KEY UPDATE",
    )
    .bind(tenant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PgBillingRepository::map_error)?
    .ok_or_else(|| CoreError::NotFound {
        resource: "tenant_account".to_string(),
        id: tenant_id.to_string(),
    })?;
    let account_id: Uuid = row.get("id");
    let balance_before: Decimal = row.get("balance");
    let credit_limit: Decimal = row.get("credit_limit");
    let balance_after = validate_adjustment_amount_and_overdraft(
        amount,
        direction,
        balance_before,
        credit_limit,
        allow_overdraft,
    )?;
    sqlx::query("UPDATE tenant_accounts SET balance = $2, updated_at = NOW() WHERE id = $1")
        .bind(account_id)
        .bind(balance_after)
        .execute(&mut *tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let transaction_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO transactions (id, tenant_id, account_id, transaction_type, amount, balance_before, balance_after, status, description)
         VALUES ($1, $2, $3, 'adjustment', $4, $5, $6, 'completed', $7)",
    )
    .bind(transaction_id)
    .bind(tenant_id)
    .bind(account_id)
    .bind(amount)
    .bind(balance_before)
    .bind(balance_after)
    .bind(description)
    .execute(&mut *tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    insert_ledger_entry(
        &mut tx,
        LedgerEntry {
            tenant_id,
            event_id: None,
            entry_type: "ADJUSTMENT",
            amount,
            direction: direction.as_str(),
            balance_before,
            balance_after,
            description: Some(description),
        },
    )
    .await?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(transaction_id)
}

#[cfg(test)]
mod batch_plan_tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    #[test]
    fn cursor_aggregates_batch_into_single_row_and_skips_zero() {
        let items = [
            ("P-B", d("0.002")),
            ("P-A", d("0")),
            ("P-A", d("0.001")),
            ("P-B", d("0.003")),
        ];
        let (maybe_row, cursor) = plan_microbatch_ledger_rows(d("10"), &items);
        assert_eq!(cursor, d("9.994"));
        let row = maybe_row.expect("single aggregated batch ledger row");
        assert_eq!(row.item_count, 3);
        assert_eq!(row.amount, d("0.006"));
        assert_eq!(row.balance_before, d("10"));
        assert_eq!(row.balance_after, d("9.994"));

        let (empty_row, unchanged_cursor) =
            plan_microbatch_ledger_rows(d("10"), &[("P-A", d("0"))]);
        assert!(empty_row.is_none());
        assert_eq!(unchanged_cursor, d("10"));
    }

    #[test]
    fn chain_is_contiguous_at_micro_precision() {
        let products: Vec<String> = (0..50).map(|i| format!("P-{i:03}")).collect();
        let items: Vec<(&str, Decimal)> = (0..500)
            .map(|i| (products[i % products.len()].as_str(), d("0.000040")))
            .collect();
        let (maybe_row, cursor) = plan_microbatch_ledger_rows(d("100.000123"), &items);
        let row = maybe_row.expect("single batch row across 50 products");
        assert_eq!(row.item_count, 500);
        assert_eq!(row.amount, d("0.020000"));
        assert_eq!(row.balance_before, d("100.000123"));
        assert_eq!(row.balance_after, d("99.980123"));
        assert_eq!(cursor, d("99.980123"));
    }

    #[test]
    fn debit_and_adjustment_validation_enforces_sign_and_credit_limit() {
        assert!(validate_non_negative_debit_amount(d("-0.000001")).is_err());
        assert!(validate_non_negative_debit_amount(d("0")).is_ok());
        assert!(validate_non_negative_debit_amount(d("0.000001")).is_ok());

        // Adjustment requires strictly positive amount
        assert!(
            validate_adjustment_amount_and_overdraft(
                d("0"),
                AdjustmentDirection::Credit,
                d("10"),
                d("5"),
                false
            )
            .is_err()
        );
        assert!(
            validate_adjustment_amount_and_overdraft(
                d("-1"),
                AdjustmentDirection::Debit,
                d("10"),
                d("5"),
                false
            )
            .is_err()
        );

        // Normal debit adjustment enforces balance_after >= -credit_limit
        assert_eq!(
            validate_adjustment_amount_and_overdraft(
                d("15.000000"),
                AdjustmentDirection::Debit,
                d("10.000000"),
                d("5.000000"),
                false
            )
            .expect("exact credit limit boundary allowed"),
            d("-5.000000")
        );
        assert!(
            validate_adjustment_amount_and_overdraft(
                d("15.000001"),
                AdjustmentDirection::Debit,
                d("10.000000"),
                d("5.000000"),
                false
            )
            .is_err()
        );

        // Super-admin reversal override permits crossing -credit_limit
        assert_eq!(
            validate_adjustment_amount_and_overdraft(
                d("15.000001"),
                AdjustmentDirection::Debit,
                d("10.000000"),
                d("5.000000"),
                true
            )
            .expect("super-admin reversal allowed"),
            d("-5.000001")
        );
    }

    #[test]
    fn fencing_and_bill_sql_invariants() {
        assert!(DIRECT_CHARGE_LOCK_ACCOUNT_SQL.contains("FOR NO KEY UPDATE"));
        assert!(
            DIRECT_CHARGE_PREQUERY_USAGE_SQL.contains("recorded_at >= $2 AND recorded_at <= $3")
        );
        assert!(DIRECT_CHARGE_PREQUERY_USAGE_SQL.contains("event_id IS NOT NULL"));
        assert!(DIRECT_CHARGE_INSERT_USAGE_SQL.contains("'charged', NOW()"));
        assert!(!DIRECT_CHARGE_INSERT_USAGE_SQL.contains("account_id"));
        assert!(!DIRECT_CHARGE_INSERT_USAGE_SQL.contains("http_method"));
        assert!(
            DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL
                .contains("r.charge_status IS DISTINCT FROM 'charged'")
        );
        for sql in [BILL_USAGE_TOTALS_SQL, BILL_SNAPSHOT_ITEMS_SQL] {
            assert!(sql.contains("charge_status = 'charged'"));
            assert!(sql.contains("billable_amount > 0"));
            assert!(sql.contains("recorded_at >= $2"));
            assert!(sql.contains("recorded_at < $3"));
            assert!(!sql.contains("recorded_at <="));
            assert!(!sql.contains("response_status < 400"));
        }
        for sql in [BILL_USAGE_TOTALS_ROLLUP_SQL, BILL_SNAPSHOT_ITEMS_ROLLUP_SQL] {
            assert!(sql.contains("FROM usage_hourly_rollup"));
            assert!(sql.contains("FROM usage_rollup_delta"));
            assert!(sql.contains("bucket_hour >= $2"));
            assert!(sql.contains("bucket_hour < $3"));
            assert!(sql.contains("billable_call_count > 0"));
        }
        assert!(BILL_SNAPSHOT_ITEMS_ROLLUP_SQL.contains("GROUP BY api_endpoint"));
    }
}

#[cfg(test)]
mod real_db_concurrency_tests {
    use super::*;
    use sqlx::Row;

    async fn connect_billing_test_pool() -> sqlx::PgPool {
        let url = std::env::var("MAZBRI_BILLING_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://postgres:postgres@127.0.0.1:5432/mazbri_billing".to_string()
        });
        sqlx::PgPool::connect(&url)
            .await
            .expect("connect MAZBRI_BILLING_TEST_DATABASE_URL")
    }

    async fn seed_test_account(pool: &sqlx::PgPool, tenant_id: Uuid, balance: Decimal) -> Uuid {
        let account_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tenant_accounts (id, tenant_id, balance, credit_limit, currency, status)
             VALUES ($1, $2, $3, 0, 'CNY', 'active')",
        )
        .bind(account_id)
        .bind(tenant_id)
        .bind(balance)
        .execute(pool)
        .await
        .expect("seed tenant_accounts");
        account_id
    }

    fn make_direct_item(tenant_id: Uuid, event_id: Uuid, amount: Decimal) -> DirectChargeItem {
        DirectChargeItem {
            event_id,
            request_id: format!("req-{}", event_id.simple()),
            tenant_id,
            product_id: Some("8000000001".to_string()),
            api_endpoint: "/v1/verify".to_string(),
            http_method: "POST".to_string(),
            response_status: 200,
            request_size: 128,
            response_size: 256,
            billing_service_duration_ms: 12,
            unit_price: amount,
            billable_units: 1,
            billable_amount: amount,
            billing_code: Some(1),
            trace_parent: None,
            fallback_enqueued_at: Utc::now(),
        }
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MAZBRI_BILLING_TEST_DATABASE_URL"]
    async fn insufficient_balance_direct_charge_leaves_zero_usage_rows_and_charges_after_topup() {
        let pool = connect_billing_test_pool().await;
        let tenant_id = Uuid::now_v7();
        let account_id = seed_test_account(&pool, tenant_id, Decimal::new(50, 2)).await;
        let event_id = Uuid::now_v7();
        let item = make_direct_item(tenant_id, event_id, Decimal::new(100, 2));

        // 1. Insufficient balance -> fallback with 0 rows inserted into usage_records (zero dead tuples).
        let mut tx = pool.begin().await.expect("begin tx");
        let outcome = direct_charge_tenant_groups_in_tx(&mut tx, std::slice::from_ref(&item))
            .await
            .expect("direct charge precheck");
        tx.commit().await.expect("commit");
        assert!(outcome.processed.is_empty());
        assert_eq!(outcome.fallbacks.len(), 1);
        assert!(matches!(
            outcome.fallbacks[0].reason,
            DirectChargeFallbackReason::InsufficientBalance { .. }
        ));

        let usage_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM usage_records WHERE event_id = $1")
                .bind(event_id)
                .fetch_one(&pool)
                .await
                .expect("count usage_records");
        assert_eq!(
            usage_count, 0,
            "insufficient balance must leave zero usage_records rows"
        );

        // 2. Top up account and retry direct charge -> succeeds once with exact remaining balance.
        sqlx::query("UPDATE tenant_accounts SET balance = balance + $1 WHERE id = $2")
            .bind(Decimal::new(200, 2))
            .bind(account_id)
            .execute(&pool)
            .await
            .expect("topup");

        let mut tx2 = pool.begin().await.expect("begin tx2");
        let outcome2 = direct_charge_tenant_groups_in_tx(&mut tx2, &[item])
            .await
            .expect("direct charge after topup");
        tx2.commit().await.expect("commit2");
        assert_eq!(outcome2.processed.len(), 1);
        assert!(outcome2.fallbacks.is_empty());
        assert_eq!(outcome2.processed[0].balance_after, Decimal::new(150, 2));
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MAZBRI_BILLING_TEST_DATABASE_URL"]
    async fn concurrent_overlapping_event_ids_zero_deadlock_zero_double_charge() {
        let pool = connect_billing_test_pool().await;
        let tenant_a = Uuid::now_v7();
        let tenant_b = Uuid::now_v7();
        let _acc_a = seed_test_account(&pool, tenant_a, Decimal::new(1000, 2)).await;
        let _acc_b = seed_test_account(&pool, tenant_b, Decimal::new(1000, 2)).await;

        let first_event_id = Uuid::now_v7();
        let second_event_id = Uuid::now_v7();
        let batch_forward = vec![
            make_direct_item(tenant_a, first_event_id, Decimal::new(125, 2)),
            make_direct_item(tenant_b, second_event_id, Decimal::new(250, 2)),
        ];
        let batch_reverse = vec![
            make_direct_item(tenant_b, second_event_id, Decimal::new(250, 2)),
            make_direct_item(tenant_a, first_event_id, Decimal::new(125, 2)),
        ];

        // Concurrent out-of-order batches with overlapping event_ids must sort locks and never 40P01 deadlock or double-charge.
        let p1 = pool.clone();
        let p2 = pool.clone();
        let (r1, r2) = tokio::join!(
            async move {
                let mut tx = p1.begin().await.expect("tx1");
                let out = direct_charge_tenant_groups_in_tx(&mut tx, &batch_forward).await;
                if out.is_ok() {
                    tx.commit().await.expect("commit1");
                }
                out
            },
            async move {
                let mut tx = p2.begin().await.expect("tx2");
                let out = direct_charge_tenant_groups_in_tx(&mut tx, &batch_reverse).await;
                if out.is_ok() {
                    tx.commit().await.expect("commit2");
                }
                out
            }
        );
        assert!(r1.is_ok(), "worker 1 failed (possible 40P01): {r1:?}");
        assert!(r2.is_ok(), "worker 2 failed (possible 40P01): {r2:?}");

        let bal_a: Decimal =
            sqlx::query_scalar("SELECT balance FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_a)
                .fetch_one(&pool)
                .await
                .expect("bal_a");
        let bal_b: Decimal =
            sqlx::query_scalar("SELECT balance FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_b)
                .fetch_one(&pool)
                .await
                .expect("bal_b");
        assert_eq!(bal_a, Decimal::new(875, 2));
        assert_eq!(bal_b, Decimal::new(750, 2));

        let ledger_items: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(item_count), 0)::bigint \
             FROM ledger_entries \
             WHERE tenant_id IN ($1, $2) AND entry_type = 'CHARGE'",
        )
        .bind(tenant_a)
        .bind(tenant_b)
        .fetch_one(&pool)
        .await
        .expect("ledger_items");
        assert_eq!(
            ledger_items, 2,
            "overlapping batches must sum to exactly 2 charged ledger items"
        );

        let usage_charged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM usage_records \
             WHERE event_id IN ($1, $2) AND charge_status = 'charged'",
        )
        .bind(first_event_id)
        .bind(second_event_id)
        .fetch_one(&pool)
        .await
        .expect("usage_charged");
        assert_eq!(usage_charged, 2);

        let fold_stats = crate::rollup::fold_rollup_deltas_once(&pool)
            .await
            .expect("fold_rollup_deltas_once");
        assert!(fold_stats.usage_rows_folded >= 2);
        assert!(fold_stats.daily_rows_folded >= 2);
        assert_folded_rollup_revenue(&pool, tenant_a, Decimal::new(125, 2)).await;
        assert_folded_rollup_revenue(&pool, tenant_b, Decimal::new(250, 2)).await;
    }

    async fn assert_folded_rollup_revenue(pool: &sqlx::PgPool, tid: Uuid, expected_rev: Decimal) {
        let rollup_rev: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(revenue), 0) FROM usage_hourly_rollup WHERE tenant_id = $1",
        )
        .bind(tid)
        .fetch_one(pool)
        .await
        .expect("rollup_rev");
        assert_eq!(rollup_rev, expected_rev);

        let daily_rev: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(revenue), 0) FROM daily_revenue_cost \
             WHERE tenant_id = $1 AND has_cost = false",
        )
        .bind(tid)
        .fetch_one(pool)
        .await
        .expect("daily_rev");
        assert_eq!(daily_rev, expected_rev);
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MAZBRI_BILLING_TEST_DATABASE_URL"]
    async fn dead_letter_reactivation_refund_conservation_and_paid_bill_immutability() {
        let pool = connect_billing_test_pool().await;
        let repo = PgBillingRepository::new(std::sync::Arc::new(pool.clone()));
        let tenant_id = Uuid::now_v7();
        let account_id = seed_test_account(&pool, tenant_id, Decimal::new(500, 2)).await;

        // 1. Dead-letter outbox row reactivation back to pending.
        let dl_event_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO usage_outbox (event_id, tenant_id, request_id, payload, status, retry_count)
             VALUES ($1, $2, $3, '{}'::jsonb, 'dead_letter', 10)",
        )
        .bind(dl_event_id)
        .bind(tenant_id)
        .bind(format!("req-dl-{}", dl_event_id.simple()))
        .execute(&pool)
        .await
        .expect("insert dead_letter");

        let reactivated = sqlx::query(
            "UPDATE usage_outbox SET status = 'pending', retry_count = 0, next_retry_at = NOW()
             WHERE event_id = $1 AND status = 'dead_letter'",
        )
        .bind(dl_event_id)
        .execute(&pool)
        .await
        .expect("reactivate dead_letter")
        .rows_affected();
        assert_eq!(reactivated, 1);

        // 2. process_refund conservation: over-refund and concurrent double-refund roll back.
        let orig_tx_id = Uuid::now_v7();
        let orig_event_id = Uuid::now_v7();
        let item = make_direct_item(tenant_id, orig_event_id, Decimal::new(200, 2));
        let mut tx = pool.begin().await.expect("tx");
        let charge = direct_charge_tenant_groups_in_tx(&mut tx, &[item])
            .await
            .expect("charge");
        tx.commit().await.expect("commit");
        let charged_tx_id = charge.processed[0].transaction_id.unwrap_or(orig_tx_id);

        // Over-refund must fail.
        let over_refund = sqlx::query("SELECT * FROM process_refund($1, $2, $3, $4, $5)")
            .bind(account_id)
            .bind(charged_tx_id)
            .bind(Decimal::new(250, 2))
            .bind("over-refund-test")
            .bind(Uuid::now_v7())
            .fetch_one(&pool)
            .await;
        assert!(
            over_refund.is_err(),
            "over-refund must be rejected by process_refund"
        );

        // Concurrent full refunds: at most one succeeds; balance never exceeds 5.00.
        let (rf1, rf2) = tokio::join!(
            sqlx::query("SELECT * FROM process_refund($1, $2, $3, $4, $5)")
                .bind(account_id)
                .bind(charged_tx_id)
                .bind(Decimal::new(200, 2))
                .bind("concurrent-refund-1")
                .bind(Uuid::now_v7())
                .fetch_one(&pool),
            sqlx::query("SELECT * FROM process_refund($1, $2, $3, $4, $5)")
                .bind(account_id)
                .bind(charged_tx_id)
                .bind(Decimal::new(200, 2))
                .bind("concurrent-refund-2")
                .bind(Uuid::now_v7())
                .fetch_one(&pool)
        );
        assert_eq!(usize::from(rf1.is_ok()) + usize::from(rf2.is_ok()), 1);

        // 3. Paid bill immutability: generate_bill must not overwrite a paid bill.
        let period_start = Utc::now() - chrono::Duration::hours(2);
        let period_end = Utc::now() - chrono::Duration::hours(1);
        let bill_id = generate_bill(&repo, tenant_id, period_start, period_end)
            .await
            .expect("generate initial bill");
        sqlx::query("UPDATE bills SET status = 'paid' WHERE id = $1")
            .bind(bill_id)
            .execute(&pool)
            .await
            .expect("mark paid");
        let row = sqlx::query("SELECT status FROM bills WHERE id = $1")
            .bind(bill_id)
            .fetch_one(&pool)
            .await
            .expect("fetch paid bill");
        assert_eq!(row.get::<String, _>("status"), "paid");

        let overwrite = generate_bill(&repo, tenant_id, period_start, period_end).await;
        assert!(
            overwrite.is_err(),
            "generate_bill must refuse to overwrite a paid bill"
        );
    }

    #[test]
    fn minute_stats_batch_delta_aggregates_colliding_shards_in_sorted_order() {
        // Two tenants whose UUID order is inverted relative to `minute_stats_shard` (low 4 bits),
        // plus a third tenant colliding on the same shard as the first.
        let t_low_uuid_high_shard = Uuid::from_u128(0x0001_0000_0000_0000_0000_0000_0000_0007);
        let t_mid_uuid_low_shard = Uuid::from_u128(0x0002_0000_0000_0000_0000_0000_0000_0002);
        let t_high_uuid_colliding = Uuid::from_u128(0x0003_0000_0000_0000_0000_0000_0000_0007);

        let m1 = DateTime::from_timestamp(1_700_000_040, 0).expect("m1");
        let m2 = DateTime::from_timestamp(1_700_000_100, 0).expect("m2");

        let mut batch = MinuteStatsBatchDelta::default();
        assert!(batch.is_empty());

        batch.merge_tenant(
            t_low_uuid_high_shard,
            TenantMinuteStatsDelta {
                usage_by_min: BTreeMap::from([(m2, 3), (m1, 2)]),
                ledger_charge_count: 5,
            },
        );
        batch.merge_tenant(
            t_mid_uuid_low_shard,
            TenantMinuteStatsDelta {
                usage_by_min: BTreeMap::from([(m1, 4)]),
                ledger_charge_count: 4,
            },
        );
        batch.merge_tenant(
            t_high_uuid_colliding,
            TenantMinuteStatsDelta {
                usage_by_min: BTreeMap::from([(m1, 1)]),
                ledger_charge_count: 2,
            },
        );

        assert!(!batch.is_empty());
        let usage_entries: Vec<((DateTime<Utc>, i16), i64)> =
            batch.usage_by_bucket_shard.into_iter().collect();
        assert_eq!(
            usage_entries,
            vec![((m1, 2), 4), ((m1, 7), 3), ((m2, 7), 3)]
        );
        let ledger_entries: Vec<(i16, i64)> = batch.ledger_by_shard.into_iter().collect();
        assert_eq!(ledger_entries, vec![(2, 4), (7, 7)]);
    }
}
