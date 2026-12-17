use super::PgBillingRepository;
use crate::charge_publisher::{ChargeReceipt, DirectChargeReceiptInput};
use crate::metrics::{BILLING_DEDUP_GUARD_REJECTED_TOTAL, DeductionRecorder};
use crate::rollup::{floor_utc_hour, floor_utc_minute, is_utc_hour_aligned, minute_stats_shard};
use crate::service::ServedBy;
use crate::types::AdjustmentDirection;
use chrono::{DateTime, NaiveDate, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::{Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::warn;
use uuid::Uuid;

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

pub(crate) const DEDUP_WINDOW_BOUNDS_SQL: &str = "SELECT \
    (((NOW() AT TIME ZONE 'UTC')::date - $1::int)::timestamp AT TIME ZONE 'UTC') AS lower_bound, \
    (NOW() + INTERVAL '1 day') AS upper_bound";

pub(crate) const DIRECT_CHARGE_LOCK_ACCOUNT_SQL: &str = "SELECT id, balance, credit_limit \
     FROM tenant_accounts WHERE tenant_id = $1 FOR NO KEY UPDATE";

pub(crate) const DIRECT_CHARGE_INSERT_DEDUP_SQL: &str = r"INSERT INTO billing_event_dedup (
    event_id, recorded_at, tenant_id, billable_amount
)
SELECT u.event_id, u.recorded_at, u.tenant_id, u.billable_amount
FROM UNNEST($1::uuid[], $2::timestamptz[], $3::uuid[], $4::numeric[])
     AS u(event_id, recorded_at, tenant_id, billable_amount)
ON CONFLICT (event_id, recorded_at) DO NOTHING
RETURNING event_id, recorded_at, billable_amount, NOW() AS charged_at";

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

/// 统计账期内已入账且正金额的调用数、数据量与基础费用（UTC 整点半开区间 `[period_start, period_end)`），
/// 单语句直查永久保留的 `usage_hourly_rollup ∪ usage_rollup_delta`。
async fn usage_totals(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(i64, i64, Decimal), CoreError> {
    let row = sqlx::query(BILL_USAGE_TOTALS_ROLLUP_SQL)
        .bind(tenant_id)
        .bind(period_start)
        .bind(period_end)
        .fetch_one(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    Ok((
        row.get::<i64, _>("total_calls"),
        row.get::<i64, _>("total_data_bytes"),
        row.get::<Decimal, _>("base_amount"),
    ))
}

async fn snapshot_bill_items_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    bill_id: Uuid,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(), CoreError> {
    let rows = sqlx::query(BILL_SNAPSHOT_ITEMS_ROLLUP_SQL)
        .bind(tenant_id)
        .bind(period_start)
        .bind(period_end)
        .fetch_all(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;

    sqlx::query("DELETE FROM bill_items WHERE bill_id = $1")
        .bind(bill_id)
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;

    for (index, row) in rows.into_iter().enumerate() {
        let api_endpoint: String = row.get("api_endpoint");
        let quantity: i64 = row.get("quantity");
        let total_units: i64 = row.get("total_units");
        let unit_price: Option<Decimal> = row.get("unit_price");
        let total: Decimal = row.get("total");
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

pub(crate) fn validate_bill_period_hour_aligned(
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(), CoreError> {
    if period_start >= period_end {
        return Err(CoreError::Validation(
            "Billing period start must be before end".to_string(),
        ));
    }
    if !is_utc_hour_aligned(period_start) || !is_utc_hour_aligned(period_end) {
        return Err(CoreError::Validation(format!(
            "Billing period [{period_start}, {period_end}) must be aligned to UTC hour boundaries"
        )));
    }
    Ok(())
}

pub(crate) async fn generate_bill(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<Uuid, CoreError> {
    validate_bill_period_hour_aligned(period_start, period_end)?;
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
    let (total_calls, total_data_bytes, base_amount) =
        usage_totals(&mut tx, tenant_id, period_start, period_end).await?;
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
    snapshot_bill_items_in_tx(&mut tx, bill_id, tenant_id, period_start, period_end).await?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(bill_id)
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
    pub served_by: ServedBy,
    pub saved_upstream_cost: Decimal,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectChargeRejectReason {
    InvalidEventId,
    DedupWindowExpired,
}

impl DirectChargeRejectReason {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidEventId => "invalid_event_id",
            Self::DedupWindowExpired => "dedup_window_expired",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DirectChargeRejected {
    pub item: DirectChargeItem,
    pub reason: DirectChargeRejectReason,
    pub message: String,
}

impl DirectChargeRejected {
    pub(crate) fn formatted_error(&self) -> String {
        format!("{}: {}", self.reason.as_str(), self.message)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DirectChargeProcessed {
    pub event_id: Uuid,
    pub newly_charged: bool,
    pub fallback_enqueued_at: DateTime<Utc>,
}

pub(crate) type GroupedDirectChargeItems = BTreeMap<Uuid, Vec<(DirectChargeItem, DateTime<Utc>)>>;

#[derive(Debug, Default)]
pub(crate) struct DirectChargeBatchOutcome {
    pub processed: Vec<DirectChargeProcessed>,
    pub fallbacks: Vec<DirectChargeFallback>,
    pub rejected: Vec<DirectChargeRejected>,
    /// All newly inserted `billing_event_dedup` rows (including 0-amount) ready for CH publishing.
    pub receipts: Vec<ChargeReceipt>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct DedupInsertedRow {
    event_id: Uuid,
    recorded_at: DateTime<Utc>,
    billable_amount: Decimal,
    charged_at: DateTime<Utc>,
}

struct SettledChargeRow<'a> {
    event_id: Uuid,
    recorded_at: DateTime<Utc>,
    charged_at: DateTime<Utc>,
    billable_amount: Decimal,
    item: &'a DirectChargeItem,
}

/// Deduplicate by `event_id`, validate `UUIDv7` + dedup retention window bounds,
/// group valid items by ascending `tenant_id`, and sort each tenant group by ascending `event_id`.
pub(crate) fn partition_and_group_direct_charge_items(
    items: &[DirectChargeItem],
    lower_bound: DateTime<Utc>,
    upper_bound: DateTime<Utc>,
) -> (GroupedDirectChargeItems, Vec<DirectChargeRejected>) {
    let mut seen_events = HashSet::with_capacity(items.len());
    let mut by_tenant: GroupedDirectChargeItems = BTreeMap::new();
    let mut rejected = Vec::new();

    for item in items {
        if !seen_events.insert(item.event_id) {
            continue;
        }
        let Some(recorded_at) = super::queries::deterministic_recorded_at(item.event_id) else {
            let reason = DirectChargeRejectReason::InvalidEventId;
            BILLING_DEDUP_GUARD_REJECTED_TOTAL
                .with_label_values(&[reason.as_str()])
                .inc();
            warn!(
                event_id = %item.event_id,
                tenant_id = %item.tenant_id,
                reason = reason.as_str(),
                "Rejecting billing event with non-UUIDv7 event_id"
            );
            rejected.push(DirectChargeRejected {
                item: item.clone(),
                reason,
                message: format!("event_id {} is not UUIDv7", item.event_id),
            });
            continue;
        };
        if recorded_at < lower_bound || recorded_at >= upper_bound {
            let reason = DirectChargeRejectReason::DedupWindowExpired;
            BILLING_DEDUP_GUARD_REJECTED_TOTAL
                .with_label_values(&[reason.as_str()])
                .inc();
            warn!(
                event_id = %item.event_id,
                tenant_id = %item.tenant_id,
                %recorded_at,
                %lower_bound,
                %upper_bound,
                reason = reason.as_str(),
                "Rejecting billing event outside billing_event_dedup retention window"
            );
            rejected.push(DirectChargeRejected {
                item: item.clone(),
                reason,
                message: format!(
                    "recorded_at {recorded_at} outside [{lower_bound}, {upper_bound})"
                ),
            });
            continue;
        }
        by_tenant
            .entry(item.tenant_id)
            .or_default()
            .push((item.clone(), recorded_at));
    }

    for group in by_tenant.values_mut() {
        group.sort_by_key(|(item, _)| item.event_id);
    }
    (by_tenant, rejected)
}

/// Shared single-transaction direct charge entry used by Redpanda consumer and `UsageOutboxWorker`.
pub(crate) async fn direct_charge_tenant_groups_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    items: &[DirectChargeItem],
    dedup_retention_days: i32,
) -> Result<DirectChargeBatchOutcome, CoreError> {
    let mut outcome = DirectChargeBatchOutcome::default();
    if items.is_empty() {
        return Ok(outcome);
    }
    let bounds_row = sqlx::query(DEDUP_WINDOW_BOUNDS_SQL)
        .bind(dedup_retention_days.max(1))
        .fetch_one(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let lower_bound: DateTime<Utc> = bounds_row.get("lower_bound");
    let upper_bound: DateTime<Utc> = bounds_row.get("upper_bound");

    let (by_tenant, rejected) =
        partition_and_group_direct_charge_items(items, lower_bound, upper_bound);
    outcome.rejected = rejected;

    let mut minute_stats = MinuteStatsBatchDelta::default();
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

fn push_pending_fallbacks(
    outcome: &mut DirectChargeBatchOutcome,
    to_insert: Vec<(DirectChargeItem, DateTime<Utc>)>,
    reason: &DirectChargeFallbackReason,
) {
    for (item, _) in to_insert {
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
    to_insert: Vec<(DirectChargeItem, DateTime<Utc>)>,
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
        receipts: Vec<ChargeReceipt>,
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

fn is_missing_partition_error(err: &CoreError) -> bool {
    if let CoreError::Database(sqlx::Error::Database(db_err)) = err
        && db_err.code().as_deref() == Some("23514")
        && db_err.message().contains("no partition of relation")
    {
        return true;
    }
    false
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
            receipts,
            minute_stats,
        }) => {
            sqlx::raw_sql("RELEASE SAVEPOINT tenant_charge")
                .execute(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
            outcome.processed.extend(processed);
            outcome.receipts.extend(receipts);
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
            push_pending_fallbacks(outcome, remaining_insert, &reason);
        }
        Err(err) => {
            if is_missing_partition_error(&err) {
                // No DEFAULT partition on `billing_event_dedup`: missing target partition must
                // fail and roll back the entire charging transaction rather than advancing offsets.
                return Err(err);
            }
            rollback_tenant_savepoint(tx).await?;
            crate::metrics::BILLING_CHARGE_BATCH_TOTAL
                .with_label_values(&["failed"])
                .inc();
            crate::metrics::record_charge_failure(crate::metrics::ChargeFailureReason::Database);
            let reason = DirectChargeFallbackReason::Database {
                message: err.to_string(),
                account_id: Some(plan.account_id),
            };
            push_pending_fallbacks(outcome, plan.to_insert, &reason);
        }
    }
    Ok(())
}

async fn direct_charge_single_tenant_group_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    group: Vec<(DirectChargeItem, DateTime<Utc>)>,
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
        for (item, _) in group {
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

    run_tenant_savepoint_direct_charge(
        tx,
        TenantSavepointCharge {
            tenant_id,
            account_id,
            balance,
            available,
            to_insert: group,
        },
        outcome,
        batch_minute_stats,
    )
    .await
}

async fn insert_dedup_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    to_insert: &[(DirectChargeItem, DateTime<Utc>)],
) -> Result<Vec<DedupInsertedRow>, CoreError> {
    if to_insert.is_empty() {
        return Ok(Vec::new());
    }
    let n = to_insert.len();
    let mut event_ids = Vec::with_capacity(n);
    let mut recorded_ats = Vec::with_capacity(n);
    let mut tenant_ids = Vec::with_capacity(n);
    let mut billable_amounts = Vec::with_capacity(n);

    for (item, rec_at) in to_insert {
        event_ids.push(item.event_id);
        recorded_ats.push(*rec_at);
        tenant_ids.push(item.tenant_id);
        billable_amounts.push(item.billable_amount);
    }

    sqlx::query_as(DIRECT_CHARGE_INSERT_DEDUP_SQL)
        .bind(&event_ids)
        .bind(&recorded_ats)
        .bind(&tenant_ids)
        .bind(&billable_amounts)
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
    fn accumulate(&mut self, row: &SettledChargeRow<'_>) {
        self.usage_total_count += 1;
        self.charged_total_count += 1;
        if row.billable_amount > Decimal::ZERO {
            self.billable_call_count += 1;
            self.billable_units += row.item.billable_units.max(0);
            self.request_bytes += row.item.request_size;
            self.response_bytes += row.item.response_size;
            self.duration_ms += i64::from(row.item.billing_service_duration_ms);
            self.revenue += row.billable_amount;
            self.min_unit_price = Some(
                self.min_unit_price
                    .map_or(row.item.unit_price, |cur| cur.min(row.item.unit_price)),
            );
        }
    }
}

async fn upsert_usage_hourly_rollup_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    settled_rows: &[SettledChargeRow<'_>],
) -> Result<(), CoreError> {
    if settled_rows.is_empty() {
        return Ok(());
    }
    let mut by_key: BTreeMap<(DateTime<Utc>, &str, &str), HourlyRollupDelta> = BTreeMap::new();
    for row in settled_rows {
        let key = (
            floor_utc_hour(row.recorded_at),
            row.item.product_id.as_deref().unwrap_or(""),
            row.item.api_endpoint.as_str(),
        );
        by_key.entry(key).or_default().accumulate(row);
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DailyRevenueCostDelta {
    revenue: Decimal,
    cbpro_revenue: Decimal,
    cache_revenue: Decimal,
    saved_upstream_cost: Decimal,
}

fn aggregate_daily_revenue_cost_deltas<'a>(
    rows: &[&SettledChargeRow<'a>],
) -> BTreeMap<(NaiveDate, &'a str), DailyRevenueCostDelta> {
    let mut by_key: BTreeMap<(NaiveDate, &'a str), DailyRevenueCostDelta> = BTreeMap::new();
    for row in rows {
        let day = (row.recorded_at + chrono::Duration::hours(8)).date_naive();
        let product_id = row.item.product_id.as_deref().unwrap_or("");
        let entry = by_key.entry((day, product_id)).or_default();
        entry.revenue += row.billable_amount;
        if row.item.served_by.is_cbpro_direct() {
            entry.cbpro_revenue += row.billable_amount;
        }
        if row.item.served_by.is_response_cache() {
            entry.cache_revenue += row.billable_amount;
        }
        if row.item.saved_upstream_cost > Decimal::ZERO {
            entry.saved_upstream_cost += row.item.saved_upstream_cost;
        }
    }
    by_key
}

async fn upsert_daily_revenue_cost_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    daily_rows: &[&SettledChargeRow<'_>],
) -> Result<(), CoreError> {
    if daily_rows.is_empty() {
        return Ok(());
    }
    let by_key = aggregate_daily_revenue_cost_deltas(daily_rows);

    let n = by_key.len();
    let mut days = Vec::with_capacity(n);
    let mut product_ids = Vec::with_capacity(n);
    let mut revenues = Vec::with_capacity(n);
    let mut cbpro_revenues = Vec::with_capacity(n);
    let mut cache_revenues = Vec::with_capacity(n);
    let mut saved_upstream_costs = Vec::with_capacity(n);
    for ((day, product_id), agg) in by_key {
        days.push(day);
        product_ids.push(product_id);
        revenues.push(agg.revenue);
        cbpro_revenues.push(agg.cbpro_revenue);
        cache_revenues.push(agg.cache_revenue);
        saved_upstream_costs.push(agg.saved_upstream_cost);
    }

    sqlx::query(
        r"INSERT INTO mazbri_billing.daily_revenue_cost_delta
            (day, tenant_id, product_id, revenue, cbpro_revenue, cache_revenue, saved_upstream_cost)
        SELECT u.day, $1, u.product_id, u.rev, u.cbpro_rev, u.cache_rev, u.saved_cost
        FROM UNNEST($2::date[], $3::varchar[], $4::numeric[], $5::numeric[], $6::numeric[], $7::numeric[])
            AS u(day, product_id, rev, cbpro_rev, cache_rev, saved_cost)",
    )
    .bind(tenant_id)
    .bind(&days)
    .bind(&product_ids)
    .bind(&revenues)
    .bind(&cbpro_revenues)
    .bind(&cache_revenues)
    .bind(&saved_upstream_costs)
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

async fn debit_and_record_batch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    plan: &TenantSavepointCharge,
    actual_total: Decimal,
    positive_rows: &[&SettledChargeRow<'_>],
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

async fn execute_tenant_direct_charge_savepoint(
    tx: &mut Transaction<'_, Postgres>,
    plan: &TenantSavepointCharge,
) -> Result<SavepointChargeOutcome, CoreError> {
    let inserted_rows = insert_dedup_rows_in_tx(tx, &plan.to_insert).await?;

    let item_by_event: HashMap<Uuid, &DirectChargeItem> = plan
        .to_insert
        .iter()
        .map(|(item, _)| (item.event_id, item))
        .collect();
    let inserted_ids: HashSet<Uuid> = inserted_rows.iter().map(|r| r.event_id).collect();

    let mut already_charged = Vec::new();
    for (item, _) in &plan.to_insert {
        if !inserted_ids.contains(&item.event_id) {
            already_charged.push(DirectChargeProcessed {
                event_id: item.event_id,
                newly_charged: false,
                fallback_enqueued_at: item.fallback_enqueued_at,
            });
        }
    }

    let mut settled_rows: Vec<SettledChargeRow<'_>> = Vec::with_capacity(inserted_rows.len());
    for row in inserted_rows {
        let Some(&item) = item_by_event.get(&row.event_id) else {
            continue;
        };
        settled_rows.push(SettledChargeRow {
            event_id: row.event_id,
            recorded_at: row.recorded_at,
            charged_at: row.charged_at,
            billable_amount: row.billable_amount,
            item,
        });
    }
    settled_rows.sort_by_key(|r| r.event_id);

    let positive_rows: Vec<&SettledChargeRow<'_>> = settled_rows
        .iter()
        .filter(|r| r.billable_amount > Decimal::ZERO)
        .collect();
    let actual_total: Decimal = positive_rows.iter().map(|r| r.billable_amount).sum();

    if actual_total > Decimal::ZERO && plan.available < actual_total {
        return Ok(SavepointChargeOutcome::InsufficientBalance {
            required: actual_total,
            already_charged,
        });
    }

    let (_batch_tx_id, _final_balance) =
        debit_and_record_batch_in_tx(tx, plan, actual_total, &positive_rows).await?;

    let daily_rows: Vec<&SettledChargeRow<'_>> = settled_rows
        .iter()
        .filter(|r| {
            r.billable_amount > Decimal::ZERO || r.item.saved_upstream_cost > Decimal::ZERO
        })
        .collect();
    upsert_usage_hourly_rollup_in_tx(tx, plan.tenant_id, &settled_rows).await?;
    upsert_daily_revenue_cost_in_tx(tx, plan.tenant_id, &daily_rows).await?;

    let mut usage_by_min: BTreeMap<DateTime<Utc>, i64> = BTreeMap::new();
    let mut receipts = Vec::with_capacity(settled_rows.len());
    let mut processed = already_charged;
    processed.reserve(settled_rows.len());

    for row in &settled_rows {
        *usage_by_min
            .entry(floor_utc_minute(row.recorded_at))
            .or_insert(0) += 1;
        receipts.push(ChargeReceipt::direct(DirectChargeReceiptInput {
            recorded_at: row.recorded_at,
            charged_at: row.charged_at,
            event_id: row.event_id,
            request_id: row.item.request_id.clone(),
            tenant_id: plan.tenant_id,
            product_id: row.item.product_id.as_deref(),
            billable_units: row.item.billable_units.max(0),
            billable_amount: row.billable_amount,
        }));
        processed.push(DirectChargeProcessed {
            event_id: row.event_id,
            newly_charged: row.billable_amount > Decimal::ZERO,
            fallback_enqueued_at: row.item.fallback_enqueued_at,
        });
    }

    let minute_stats = TenantMinuteStatsDelta {
        usage_by_min,
        ledger_charge_count: positive_rows.len(),
    };

    Ok(SavepointChargeOutcome::Committed {
        processed,
        receipts,
        minute_stats,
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
    positive_rows: &[&SettledChargeRow<'_>],
) -> Result<Option<Uuid>, CoreError> {
    let Some(first) = positive_rows.first() else {
        return Ok(None);
    };
    let product_amounts: Vec<(&str, Decimal)> = positive_rows
        .iter()
        .map(|row| {
            (
                row.item.product_id.as_deref().unwrap_or(""),
                row.billable_amount,
            )
        })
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
    let batch_ref_id = first.event_id.to_string();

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

    fn make_item(tenant_id: Uuid, event_id: Uuid, amount: Decimal) -> DirectChargeItem {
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
            served_by: ServedBy::Upstream,
            saved_upstream_cost: Decimal::ZERO,
        }
    }

    fn uuid_v7_at(ts: DateTime<Utc>) -> Uuid {
        let secs = u64::try_from(ts.timestamp().max(0)).unwrap_or(0);
        let subsec_nanos = ts.timestamp_subsec_nanos();
        let ctx = uuid::ContextV7::new();
        Uuid::new_v7(uuid::Timestamp::from_unix(&ctx, secs, subsec_nanos))
    }

    #[test]
    fn dedup_guard_rejects_non_v7_expired_and_future_and_deduplicates_valid() {
        let now = Utc::now();
        let lower = crate::rollup::dedup_retention_lower_bound(now, 3);
        let upper = now + chrono::Duration::days(1);
        let tenant = Uuid::now_v7();

        let valid_v7 = Uuid::now_v7();
        let non_v7 = Uuid::new_v4();
        let expired_v7 = uuid_v7_at(lower - chrono::Duration::seconds(1));
        let future_v7 = uuid_v7_at(upper + chrono::Duration::seconds(10));

        let items = vec![
            make_item(tenant, valid_v7, d("0.01")),
            make_item(tenant, valid_v7, d("0.01")), // batch duplicate
            make_item(tenant, non_v7, d("0.01")),
            make_item(tenant, expired_v7, d("0.01")),
            make_item(tenant, future_v7, d("0.01")),
        ];
        let (grouped, rejected) = partition_and_group_direct_charge_items(&items, lower, upper);
        assert_eq!(grouped.get(&tenant).map(Vec::len), Some(1));
        assert_eq!(grouped[&tenant][0].0.event_id, valid_v7);
        assert_eq!(rejected.len(), 3);
        assert_eq!(rejected[0].reason, DirectChargeRejectReason::InvalidEventId);
        assert_eq!(
            rejected[1].reason,
            DirectChargeRejectReason::DedupWindowExpired
        );
        assert_eq!(
            rejected[2].reason,
            DirectChargeRejectReason::DedupWindowExpired
        );
    }

    #[test]
    fn bill_period_validation_enforces_utc_hour_alignment() {
        let s = DateTime::parse_from_rfc3339("2026-12-15T16:00:00Z")
            .expect("ts")
            .to_utc();
        let e = DateTime::parse_from_rfc3339("2026-12-16T16:00:00Z")
            .expect("ts")
            .to_utc();
        assert!(validate_bill_period_hour_aligned(s, e).is_ok());
        assert!(validate_bill_period_hour_aligned(e, s).is_err());
        let non_hour = DateTime::parse_from_rfc3339("2026-12-16T15:59:59.999Z")
            .expect("ts")
            .to_utc();
        assert!(validate_bill_period_hour_aligned(s, non_hour).is_err());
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
    fn fencing_dedup_and_bill_sql_invariants() {
        assert!(DIRECT_CHARGE_LOCK_ACCOUNT_SQL.contains("FOR NO KEY UPDATE"));
        assert!(DIRECT_CHARGE_INSERT_DEDUP_SQL.contains("INSERT INTO billing_event_dedup"));
        assert!(
            DIRECT_CHARGE_INSERT_DEDUP_SQL
                .contains("ON CONFLICT (event_id, recorded_at) DO NOTHING")
        );
        assert!(
            DIRECT_CHARGE_INSERT_DEDUP_SQL
                .contains("RETURNING event_id, recorded_at, billable_amount, NOW() AS charged_at")
        );
        assert!(DEDUP_WINDOW_BOUNDS_SQL.contains("(NOW() AT TIME ZONE 'UTC')::date - $1::int"));
        for sql in [BILL_USAGE_TOTALS_ROLLUP_SQL, BILL_SNAPSHOT_ITEMS_ROLLUP_SQL] {
            assert!(sql.contains("FROM usage_hourly_rollup"));
            assert!(sql.contains("FROM usage_rollup_delta"));
            assert!(sql.contains("bucket_hour >= $2"));
            assert!(sql.contains("bucket_hour < $3"));
            assert!(sql.contains("billable_call_count > 0"));
        }
        assert!(BILL_SNAPSHOT_ITEMS_ROLLUP_SQL.contains("GROUP BY api_endpoint"));
    }

    #[test]
    fn minute_stats_batch_delta_aggregates_colliding_shards_in_sorted_order() {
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
                ledger_charge_count: 1,
            },
        );

        let keys: Vec<(DateTime<Utc>, i16)> = batch.usage_by_bucket_shard.keys().copied().collect();
        assert_eq!(keys, vec![(m1, 2), (m1, 7), (m2, 7)]);
        assert_eq!(batch.usage_by_bucket_shard[&(m1, 7)], 3);
        assert_eq!(batch.ledger_by_shard[&7], 6);
        assert_eq!(batch.ledger_by_shard[&2], 4);
    }

    #[test]
    fn aggregate_daily_revenue_cost_deltas_tracks_served_by_and_zero_price_savings() {
        let tenant = Uuid::now_v7();
        let ts = DateTime::parse_from_rfc3339("2026-12-17T02:00:00Z")
            .expect("ts")
            .to_utc();
        let expected_day = (ts + chrono::Duration::hours(8)).date_naive();

        let mut i_upstream = make_item(tenant, Uuid::now_v7(), d("0.100000"));
        i_upstream.served_by = ServedBy::Upstream;

        let mut i_cache = make_item(tenant, Uuid::now_v7(), d("0.200000"));
        i_cache.served_by = ServedBy::ResponseCache;

        let mut i_inline = make_item(tenant, Uuid::now_v7(), d("0.300000"));
        i_inline.served_by = ServedBy::CbproInline;
        i_inline.saved_upstream_cost = d("0.050000");

        let mut i_zero_price_vault = make_item(tenant, Uuid::now_v7(), Decimal::ZERO);
        i_zero_price_vault.product_id = Some("8000000002".to_string());
        i_zero_price_vault.served_by = ServedBy::CbproVault;
        i_zero_price_vault.saved_upstream_cost = d("0.120000");

        let mut i_fallback = make_item(tenant, Uuid::now_v7(), Decimal::ZERO);
        i_fallback.served_by = ServedBy::CbproFallback;

        let settled = [
            SettledChargeRow {
                event_id: i_upstream.event_id,
                recorded_at: ts,
                charged_at: ts,
                billable_amount: i_upstream.billable_amount,
                item: &i_upstream,
            },
            SettledChargeRow {
                event_id: i_cache.event_id,
                recorded_at: ts,
                charged_at: ts,
                billable_amount: i_cache.billable_amount,
                item: &i_cache,
            },
            SettledChargeRow {
                event_id: i_inline.event_id,
                recorded_at: ts,
                charged_at: ts,
                billable_amount: i_inline.billable_amount,
                item: &i_inline,
            },
            SettledChargeRow {
                event_id: i_zero_price_vault.event_id,
                recorded_at: ts,
                charged_at: ts,
                billable_amount: i_zero_price_vault.billable_amount,
                item: &i_zero_price_vault,
            },
            SettledChargeRow {
                event_id: i_fallback.event_id,
                recorded_at: ts,
                charged_at: ts,
                billable_amount: i_fallback.billable_amount,
                item: &i_fallback,
            },
        ];

        let daily_rows: Vec<&SettledChargeRow<'_>> = settled
            .iter()
            .filter(|r| {
                r.billable_amount > Decimal::ZERO || r.item.saved_upstream_cost > Decimal::ZERO
            })
            .collect();
        let agg = aggregate_daily_revenue_cost_deltas(&daily_rows);

        let p1 = agg[&(expected_day, "8000000001")];
        assert_eq!(p1.revenue, d("0.600000"));
        assert_eq!(p1.cbpro_revenue, d("0.300000"));
        assert_eq!(p1.cache_revenue, d("0.200000"));
        assert_eq!(p1.saved_upstream_cost, d("0.050000"));

        let p2 = agg[&(expected_day, "8000000002")];
        assert_eq!(p2.revenue, Decimal::ZERO);
        assert_eq!(p2.cbpro_revenue, Decimal::ZERO);
        assert_eq!(p2.cache_revenue, Decimal::ZERO);
        assert_eq!(p2.saved_upstream_cost, d("0.120000"));
    }
}

#[cfg(test)]
mod real_db_concurrency_tests {
    use super::*;
    use crate::rollup::DEFAULT_DEDUP_RETENTION_DAYS;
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
            "INSERT INTO tenant_accounts (id, tenant_id, balance, credit_limit, status)
             VALUES ($1, $2, $3, 0, 'active')",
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
            served_by: ServedBy::Upstream,
            saved_upstream_cost: Decimal::ZERO,
        }
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MAZBRI_BILLING_TEST_DATABASE_URL"]
    async fn insufficient_balance_direct_charge_leaves_zero_dedup_rows_and_charges_after_topup() {
        let pool = connect_billing_test_pool().await;
        let tenant_id = Uuid::now_v7();
        let account_id = seed_test_account(&pool, tenant_id, Decimal::new(50, 2)).await;
        let event_id = Uuid::now_v7();
        let item = make_direct_item(tenant_id, event_id, Decimal::new(100, 2));

        let mut tx = pool.begin().await.expect("begin tx");
        let outcome = direct_charge_tenant_groups_in_tx(
            &mut tx,
            std::slice::from_ref(&item),
            DEFAULT_DEDUP_RETENTION_DAYS,
        )
        .await
        .expect("direct charge precheck");
        tx.commit().await.expect("commit");
        assert!(outcome.processed.is_empty());
        assert_eq!(outcome.receipts.len(), 0);
        assert_eq!(outcome.fallbacks.len(), 1);
        assert!(matches!(
            outcome.fallbacks[0].reason,
            DirectChargeFallbackReason::InsufficientBalance { .. }
        ));

        let dedup_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM billing_event_dedup WHERE event_id = $1")
                .bind(event_id)
                .fetch_one(&pool)
                .await
                .expect("count billing_event_dedup");
        assert_eq!(
            dedup_count, 0,
            "insufficient balance must leave zero billing_event_dedup rows"
        );

        sqlx::query("UPDATE tenant_accounts SET balance = balance + $1 WHERE id = $2")
            .bind(Decimal::new(200, 2))
            .bind(account_id)
            .execute(&pool)
            .await
            .expect("topup");

        let mut tx2 = pool.begin().await.expect("begin tx2");
        let outcome2 =
            direct_charge_tenant_groups_in_tx(&mut tx2, &[item], DEFAULT_DEDUP_RETENTION_DAYS)
                .await
                .expect("direct charge after topup");
        tx2.commit().await.expect("commit2");
        assert_eq!(outcome2.processed.len(), 1);
        assert_eq!(outcome2.receipts.len(), 1);
        assert!(outcome2.fallbacks.is_empty());
        let bal_after: Decimal =
            sqlx::query_scalar("SELECT balance FROM tenant_accounts WHERE id = $1")
                .bind(account_id)
                .fetch_one(&pool)
                .await
                .expect("balance after topup");
        assert_eq!(bal_after, Decimal::new(150, 2));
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

        let p1 = pool.clone();
        let p2 = pool.clone();
        let (r1, r2) = tokio::join!(
            async move {
                let mut tx = p1.begin().await.expect("tx1");
                let out = direct_charge_tenant_groups_in_tx(
                    &mut tx,
                    &batch_forward,
                    DEFAULT_DEDUP_RETENTION_DAYS,
                )
                .await;
                if out.is_ok() {
                    tx.commit().await.expect("commit1");
                }
                out
            },
            async move {
                let mut tx = p2.begin().await.expect("tx2");
                let out = direct_charge_tenant_groups_in_tx(
                    &mut tx,
                    &batch_reverse,
                    DEFAULT_DEDUP_RETENTION_DAYS,
                )
                .await;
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

        let dedup_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM billing_event_dedup WHERE event_id IN ($1, $2)",
        )
        .bind(first_event_id)
        .bind(second_event_id)
        .fetch_one(&pool)
        .await
        .expect("dedup_rows");
        assert_eq!(dedup_rows, 2);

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
    async fn paid_bill_immutability_and_hour_aligned_period() {
        let pool = connect_billing_test_pool().await;
        let repo = PgBillingRepository::new(std::sync::Arc::new(pool.clone()));
        let tenant_id = Uuid::now_v7();
        let _account_id = seed_test_account(&pool, tenant_id, Decimal::new(500, 2)).await;

        let period_end = floor_utc_hour(Utc::now());
        let period_start = period_end - chrono::Duration::hours(1);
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
}
