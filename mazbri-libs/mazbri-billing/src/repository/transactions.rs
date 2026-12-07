use super::{DeductAndRecordResult, PgBillingRepository};
use crate::metrics::DeductionRecorder;
use crate::queue::ChargeQueue;
use crate::service::UsageRecord;
use crate::types::{AdjustmentDirection, FencedChargeItem, RecordUsageOutcome};
use chrono::{DateTime, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::{Postgres, Row, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

pub(crate) const FENCE_SINGLE_QUEUE_SQL: &str = "UPDATE usage_charge_queue \
     SET status = 'completed', processed_at = NOW() \
     WHERE id = $1 AND status = 'processing' AND lease_seq = $2";

pub(crate) const FENCE_BATCH_QUEUE_SQL: &str = r"SELECT q.id
   FROM usage_charge_queue q, UNNEST($1::uuid[], $2::bigint[]) AS u(id, seq)
   WHERE q.id = u.id AND q.status = 'processing' AND q.lease_seq = u.seq
   FOR UPDATE OF q";

pub(crate) const MARK_SINGLE_USAGE_CHARGED_SQL: &str = "UPDATE usage_records \
     SET charge_status = 'charged', charged_at = NOW() \
     WHERE id = $1 AND charge_queue_id = $2 \
       AND (charge_status IS NULL OR charge_status != 'charged') \
     RETURNING event_id";

pub(crate) const MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL: &str = "UPDATE usage_records r \
     SET charge_status = 'charged', charged_at = NOW() \
     WHERE r.id = $1 AND r.charge_queue_id = $2 \
       AND r.recorded_at >= $3 AND r.recorded_at <= $4 \
       AND (r.charge_status IS NULL OR r.charge_status != 'charged') \
     RETURNING r.event_id";

pub(crate) const MARK_BATCH_USAGE_CHARGED_SQL: &str = r"UPDATE usage_records r
   SET charge_status = 'charged', charged_at = NOW()
   FROM UNNEST($1::uuid[], $2::bigint[]) AS u(qid, rid)
   WHERE r.id = u.rid AND r.charge_queue_id = u.qid
     AND (r.charge_status IS NULL OR r.charge_status != 'charged')
   RETURNING r.id, r.event_id";

pub(crate) const MARK_BATCH_USAGE_CHARGED_PRUNED_SQL: &str = r"UPDATE usage_records r
   SET charge_status = 'charged', charged_at = NOW()
   FROM UNNEST($1::uuid[], $2::bigint[], $3::timestamptz[]) AS u(qid, rid, rec_at)
   WHERE r.id = u.rid AND r.charge_queue_id = u.qid
     AND r.recorded_at = u.rec_at
     AND r.recorded_at >= $4 AND r.recorded_at <= $5
     AND (r.charge_status IS NULL OR r.charge_status != 'charged')
   RETURNING r.id, r.event_id";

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

pub(crate) const BILL_SNAPSHOT_ITEMS_SQL: &str = "SELECT
    api_endpoint,
    COUNT(*) as quantity,
    COALESCE(SUM(billable_units), 0)::BIGINT as total_units,
    COALESCE(MIN(unit_price), 0) as unit_price,
    COALESCE(SUM(billable_amount), 0) as total
 FROM usage_records
 WHERE tenant_id = $1
   AND recorded_at >= $2
   AND recorded_at < $3
   AND charge_status = 'charged'
   AND billable_amount > 0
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

#[must_use]
fn ensure_charge_event_id(event_id: Option<Uuid>, usage_record_id: i64) -> Uuid {
    event_id.filter(|id| !id.is_nil()).unwrap_or_else(|| {
        let low = u64::from_be_bytes(usage_record_id.to_be_bytes());
        Uuid::from_u64_pair(0x4d41_5a42_5249_4348, low)
    })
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

/// 统计账期内已入账且正金额的调用数、数据量与基础费用（左闭右开 `[period_start, period_end)`）。
async fn usage_totals(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(i64, i64, Decimal), CoreError> {
    let usage_row = sqlx::query(BILL_USAGE_TOTALS_SQL)
        .bind(tenant_id)
        .bind(period_start)
        .bind(period_end)
        .fetch_one(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let total_calls: i64 = usage_row.get("total_calls");
    let total_data_bytes: i64 = usage_row.get("total_data_bytes");
    let base_amount: Decimal = usage_row.get("base_amount");
    Ok((total_calls, total_data_bytes, base_amount))
}

async fn snapshot_bill_items_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    bill_id: Uuid,
    tenant_id: Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<(), CoreError> {
    let rows = sqlx::query(BILL_SNAPSHOT_ITEMS_SQL)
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
        sqlx::query(
            "INSERT INTO bill_items (
                bill_id, item_key, description,
                quantity, total_units, unit_price, total, metadata
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(bill_id)
        .bind(format!("item-{}", index + 1))
        .bind(row.get::<String, _>("api_endpoint"))
        .bind(row.get::<i64, _>("quantity"))
        .bind(row.get::<i64, _>("total_units"))
        .bind(row.get::<Decimal, _>("unit_price"))
        .bind(row.get::<Decimal, _>("total"))
        .bind(serde_json::json!({ "source": "customer_usage" }))
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    }
    Ok(())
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
    let (total_calls, total_data_bytes, base_amount) =
        usage_totals(&mut tx, tenant_id, period_start, period_end).await?;
    let bill_id = if let Some((bill_id, _)) = existing_bill {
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
        .bind(account_id)
        .bind(total_calls)
        .bind(total_data_bytes)
        .bind(base_amount)
        .bind(base_amount)
        .execute(&mut *tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
        bill_id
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
        .bind(tenant_id)
        .bind(account_id)
        .bind(period_start)
        .bind(period_end)
        .bind(total_calls)
        .bind(total_data_bytes)
        .bind(base_amount)
        .bind(Decimal::ZERO)
        .bind(Decimal::ZERO)
        .bind(base_amount)
        .fetch_one(&mut *tx)
        .await
        .map_err(PgBillingRepository::map_error)?
    };
    snapshot_bill_items_in_tx(&mut tx, bill_id, tenant_id, period_start, period_end).await?;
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

async fn mark_single_usage_charged_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    usage_record_id: i64,
    queue_id: Uuid,
    recorded_at: Option<DateTime<Utc>>,
) -> Result<Option<sqlx::postgres::PgRow>, CoreError> {
    if let Some(ts) = recorded_at {
        sqlx::query(MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL)
            .bind(usage_record_id)
            .bind(queue_id)
            .bind(ts)
            .bind(ts)
            .fetch_optional(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)
    } else {
        sqlx::query(MARK_SINGLE_USAGE_CHARGED_SQL)
            .bind(usage_record_id)
            .bind(queue_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(PgBillingRepository::map_error)
    }
}

async fn deduct_and_record_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    account_id: Uuid,
    item: FencedChargeItem,
) -> Result<DeductAndRecordResult, CoreError> {
    let FencedChargeItem {
        queue_id,
        lease_seq,
        usage_record_id,
        amount,
        recorded_at,
    } = item;
    validate_non_negative_debit_amount(amount)?;
    // Step 1: Monotonic lease fence on usage_charge_queue inside the same PG transaction.
    let fenced = sqlx::query(FENCE_SINGLE_QUEUE_SQL)
        .bind(queue_id)
        .bind(lease_seq)
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    if fenced.rows_affected() == 0 {
        let bal = current_balance_in_tx(tx, tenant_id).await?;
        return Ok(DeductAndRecordResult {
            transaction_id: Uuid::nil(),
            balance_before: bal,
            balance_after: bal,
            charged_items: 0,
        });
    }

    if amount.is_zero() {
        let bal = current_balance_in_tx(tx, tenant_id).await?;
        return Ok(DeductAndRecordResult {
            transaction_id: Uuid::nil(),
            balance_before: bal,
            balance_after: bal,
            charged_items: 0,
        });
    }

    // Step 2: Transition usage_records with `charge_status != 'charged'` guard and read event_id.
    let usage_row =
        mark_single_usage_charged_in_tx(tx, usage_record_id, queue_id, recorded_at).await?;
    let Some(usage_row) = usage_row else {
        let bal = current_balance_in_tx(tx, tenant_id).await?;
        return Ok(DeductAndRecordResult {
            transaction_id: Uuid::nil(),
            balance_before: bal,
            balance_after: bal,
            charged_items: 0,
        });
    };
    let raw_event_id: Option<Uuid> = usage_row.get("event_id");
    let interaction_event_id = ensure_charge_event_id(raw_event_id, usage_record_id);

    // Step 3: Debit balance, write transaction & ledger entry with non-null interaction_event_id.
    let (balance_before, balance_after) = debit_balance(tx, tenant_id, amount).await?;
    let transaction_id = Uuid::now_v7();
    sqlx::query(
        r"INSERT INTO transactions
           (id, tenant_id, account_id, transaction_type, amount,
            balance_before, balance_after, reference_type, reference_id,
            description, status)
           VALUES ($1, $2, $3, 'charge', $4, $5, $6, 'usage', $7, $8, 'completed')",
    )
    .bind(transaction_id)
    .bind(tenant_id)
    .bind(account_id)
    .bind(amount)
    .bind(balance_before)
    .bind(balance_after)
    .bind(usage_record_id.to_string())
    .bind(format!("Usage charge for record {usage_record_id}"))
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    insert_ledger_entry(
        tx,
        LedgerEntry {
            tenant_id,
            event_id: Some(interaction_event_id),
            entry_type: "CHARGE",
            amount,
            direction: "DEBIT",
            balance_before,
            balance_after,
            description: Some(&format!("Usage record {usage_record_id}")),
        },
    )
    .await?;

    sqlx::query("UPDATE usage_charge_queue SET transaction_id = $2 WHERE id = $1")
        .bind(queue_id)
        .bind(transaction_id)
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;

    Ok(DeductAndRecordResult {
        transaction_id,
        balance_before,
        balance_after,
        charged_items: 1,
    })
}

pub(crate) async fn deduct_and_record(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    account_id: Uuid,
    item: FencedChargeItem,
) -> Result<DeductAndRecordResult, CoreError> {
    validate_non_negative_debit_amount(item.amount)?;
    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;
    let result = deduct_and_record_in_tx(&mut tx, tenant_id, account_id, item).await?;
    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(result)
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
     charge_queue_id, billable_amount \
     FROM usage_records \
     WHERE recorded_at >= $2 AND recorded_at <= $3 AND event_id = ANY($1)";

pub(crate) const DIRECT_CHARGE_INSERT_USAGE_SQL: &str = r"INSERT INTO usage_records (
    tenant_id, account_id, api_endpoint, http_method, response_status,
    request_size, response_size, billing_service_duration_ms,
    unit_price, billable_amount, billable_units,
    product_id, billing_code, event_id, request_id,
    charge_status, charge_queue_id, charged_at, recorded_at
)
SELECT u.tenant_id, u.account_id, u.api_endpoint, u.http_method, u.response_status,
       u.request_size, u.response_size, u.billing_service_duration_ms,
       u.unit_price, u.billable_amount, u.billable_units,
       u.product_id, u.billing_code, u.event_id, u.request_id,
       'charged', NULL::uuid, NOW(), u.recorded_at
FROM UNNEST(
    $1::uuid[], $2::uuid[], $3::varchar[], $4::varchar[], $5::int4[],
    $6::bigint[], $7::bigint[], $8::int4[],
    $9::numeric[], $10::numeric[], $11::bigint[],
    $12::varchar[], $13::int2[], $14::uuid[], $15::varchar[],
    $16::timestamptz[]
) AS u(
    tenant_id, account_id, api_endpoint, http_method, response_status,
    request_size, response_size, billing_service_duration_ms,
    unit_price, billable_amount, billable_units,
    product_id, billing_code, event_id, request_id, recorded_at
)
ON CONFLICT (event_id, recorded_at) WHERE event_id IS NOT NULL DO NOTHING
RETURNING id, event_id, billable_amount";

pub(crate) const DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL: &str = r"UPDATE usage_records r
SET charge_status = 'charged', charged_at = NOW()
FROM UNNEST($1::bigint[], $2::timestamptz[]) AS u(rid, rec_at)
WHERE r.id = u.rid
  AND r.recorded_at = u.rec_at
  AND r.recorded_at >= $3
  AND r.recorded_at <= $4
  AND r.charge_queue_id IS NULL
  AND r.charge_status IS DISTINCT FROM 'charged'
RETURNING r.id, r.event_id, r.billable_amount";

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
    let by_tenant = group_and_sort_direct_charge_items(items);
    for (tenant_id, group) in by_tenant {
        direct_charge_single_tenant_group_in_tx(tx, tenant_id, group, &mut outcome).await?;
    }
    Ok(outcome)
}

struct ExistingUsageInfo {
    id: i64,
    charge_status: Option<String>,
    charge_queue_id: Option<Uuid>,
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
                    charge_queue_id: row.get("charge_queue_id"),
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
    to_insert: Vec<(DirectChargeItem, DateTime<Utc>)>,
    to_update: Vec<(i64, DirectChargeItem, DateTime<Utc>, Decimal)>,
    bounds: (DateTime<Utc>, DateTime<Utc>),
}

async fn run_tenant_savepoint_direct_charge(
    tx: &mut Transaction<'_, Postgres>,
    plan: TenantSavepointCharge,
    outcome: &mut DirectChargeBatchOutcome,
) -> Result<(), CoreError> {
    let TenantSavepointCharge {
        tenant_id,
        account_id,
        balance,
        to_insert,
        to_update,
        bounds,
    } = plan;
    sqlx::raw_sql("SAVEPOINT tenant_charge")
        .execute(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;

    match execute_tenant_direct_charge_savepoint(
        tx, tenant_id, account_id, balance, &to_insert, &to_update, bounds,
    )
    .await
    {
        Ok(processed) => {
            sqlx::raw_sql("RELEASE SAVEPOINT tenant_charge")
                .execute(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
            outcome.processed.extend(processed);
        }
        Err(err) => {
            sqlx::raw_sql("ROLLBACK TO SAVEPOINT tenant_charge")
                .execute(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
            sqlx::raw_sql("RELEASE SAVEPOINT tenant_charge")
                .execute(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
            crate::metrics::BILLING_CHARGE_BATCH_TOTAL
                .with_label_values(&["failed"])
                .inc();
            crate::metrics::record_charge_failure(crate::metrics::ChargeFailureReason::Database);
            let reason = DirectChargeFallbackReason::Database {
                message: err.to_string(),
                account_id: Some(account_id),
            };
            push_pending_fallbacks(outcome, to_insert, to_update, &reason);
        }
    }
    Ok(())
}

async fn direct_charge_single_tenant_group_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    group: Vec<DirectChargeItem>,
    outcome: &mut DirectChargeBatchOutcome,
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

    let event_ids: Vec<Uuid> = group.iter().map(|i| i.event_id).collect();
    let recorded_ats: Vec<DateTime<Utc>> = group
        .iter()
        .map(|i| super::queries::deterministic_recorded_at(i.event_id))
        .collect();
    let min_ts = *recorded_ats.iter().min().expect("non-empty group");
    let max_ts = *recorded_ats.iter().max().expect("non-empty group");

    let existing = prequery_existing_usage_in_tx(tx, &event_ids, min_ts, max_ts).await?;
    let mut to_insert: Vec<(DirectChargeItem, DateTime<Utc>)> = Vec::new();
    let mut to_update: Vec<(i64, DirectChargeItem, DateTime<Utc>, Decimal)> = Vec::new();

    for (item, rec_at) in group.into_iter().zip(recorded_ats) {
        if let Some(ex) = existing.get(&item.event_id) {
            if ex.charge_status.as_deref() == Some("charged") || ex.charge_queue_id.is_some() {
                outcome.processed.push(DirectChargeProcessed {
                    event_id: item.event_id,
                    usage_record_id: ex.id,
                    transaction_id: ex.charge_queue_id,
                    charged_amount: ex.billable_amount,
                    balance_after: balance,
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
    let available = balance + credit_limit;
    if requested_total > Decimal::ZERO && available < requested_total {
        DeductionRecorder::new(requested_total).record_insufficient();
        crate::metrics::BILLING_CHARGE_BATCH_TOTAL
            .with_label_values(&["insufficient"])
            .inc();
        crate::metrics::record_charge_failure(
            crate::metrics::ChargeFailureReason::InsufficientBalance,
        );
        let reason = DirectChargeFallbackReason::InsufficientBalance {
            required: requested_total,
            available,
            account_id,
        };
        push_pending_fallbacks(outcome, to_insert, to_update, &reason);
        return Ok(());
    }

    run_tenant_savepoint_direct_charge(
        tx,
        TenantSavepointCharge {
            tenant_id,
            account_id,
            balance,
            to_insert,
            to_update,
            bounds: (min_ts, max_ts),
        },
        outcome,
    )
    .await
}

async fn insert_direct_usage_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    account_id: Uuid,
    to_insert: &[(DirectChargeItem, DateTime<Utc>)],
) -> Result<Vec<(i64, Uuid, Decimal)>, CoreError> {
    if to_insert.is_empty() {
        return Ok(Vec::new());
    }
    let n = to_insert.len();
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
    let mut recorded_ats = Vec::with_capacity(n);

    for (item, rec_at) in to_insert {
        tenant_ids.push(item.tenant_id);
        account_ids.push(account_id);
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
        recorded_ats.push(*rec_at);
    }

    sqlx::query_as(DIRECT_CHARGE_INSERT_USAGE_SQL)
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
        .bind(&recorded_ats)
        .fetch_all(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)
}

async fn execute_tenant_direct_charge_savepoint(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    account_id: Uuid,
    current_balance: Decimal,
    to_insert: &[(DirectChargeItem, DateTime<Utc>)],
    to_update: &[(i64, DirectChargeItem, DateTime<Utc>, Decimal)],
    (min_ts, max_ts): (DateTime<Utc>, DateTime<Utc>),
) -> Result<Vec<DirectChargeProcessed>, CoreError> {
    let mut transitioned: HashMap<Uuid, (i64, Decimal)> =
        HashMap::with_capacity(to_insert.len() + to_update.len());
    for (rid, ev, amt) in insert_direct_usage_rows_in_tx(tx, account_id, to_insert).await? {
        transitioned.insert(ev, (rid, amt));
    }
    if !to_update.is_empty() {
        let rids: Vec<i64> = to_update.iter().map(|(rid, _, _, _)| *rid).collect();
        let rec_ats: Vec<DateTime<Utc>> = to_update.iter().map(|(_, _, ts, _)| *ts).collect();
        let updated_rows: Vec<(i64, Option<Uuid>, Decimal)> =
            sqlx::query_as(DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL)
                .bind(&rids)
                .bind(&rec_ats)
                .bind(min_ts)
                .bind(max_ts)
                .fetch_all(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?;
        for (rid, ev_opt, amt) in updated_rows {
            if let Some(ev) = ev_opt {
                transitioned.insert(ev, (rid, amt));
            }
        }
    }

    let mut ordered_items: Vec<(&DirectChargeItem, i64, Decimal)> =
        Vec::with_capacity(transitioned.len());
    for (item, _) in to_insert {
        if let Some(&(rid, amt)) = transitioned.get(&item.event_id) {
            ordered_items.push((item, rid, amt));
        }
    }
    for (_, item, _, _) in to_update {
        if let Some(&(rid, amt)) = transitioned.get(&item.event_id) {
            ordered_items.push((item, rid, amt));
        }
    }
    ordered_items.sort_by_key(|(item, _, _)| item.event_id);

    let positive_rows: Vec<(&DirectChargeItem, i64, Decimal)> = ordered_items
        .iter()
        .copied()
        .filter(|(_, _, amt)| *amt > Decimal::ZERO)
        .collect();
    let actual_total: Decimal = positive_rows.iter().map(|(_, _, amt)| *amt).sum();

    let (batch_tx_id, final_balance) = if actual_total > Decimal::ZERO {
        let (balance_before_batch, balance_after_final) =
            debit_balance(tx, tenant_id, actual_total).await?;
        let plan_inputs: Vec<(Uuid, i64, Decimal)> = positive_rows
            .iter()
            .map(|(item, rid, amt)| (item.event_id, *rid, *amt))
            .collect();
        let event_ids: Vec<Uuid> = positive_rows
            .iter()
            .map(|(item, _, _)| item.event_id)
            .collect();
        let (plan, cursor) = plan_batch_charges(balance_before_batch, &plan_inputs, Uuid::now_v7);
        if cursor != balance_after_final {
            return Err(CoreError::Validation(format!(
                "batch balance cursor mismatch: cursor {cursor} != db {balance_after_final}"
            )));
        }
        let tx_id = insert_batch_charge_rows(tx, tenant_id, account_id, &plan, &event_ids).await?;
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
        (tx_id, balance_after_final)
    } else {
        (None, current_balance)
    };

    Ok(ordered_items
        .into_iter()
        .map(|(item, rid, amt)| DirectChargeProcessed {
            event_id: item.event_id,
            usage_record_id: rid,
            transaction_id: (amt > Decimal::ZERO).then_some(batch_tx_id).flatten(),
            charged_amount: amt,
            balance_after: final_balance,
            newly_charged: amt > Decimal::ZERO,
            fallback_enqueued_at: item.fallback_enqueued_at,
        })
        .collect())
}

pub(crate) async fn record_usage_and_charge(
    repo: &PgBillingRepository,
    record: &UsageRecord,
    _async_queue: Option<&ChargeQueue>,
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
        http_method: record.http_method.clone(),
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
            "SELECT id, charge_queue_id, billable_amount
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
            transaction_id: existing.get("charge_queue_id"),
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

/// One planned charge line inside a tenant batch (pure, computed before balance cursor commit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedCharge {
    pub queue_id: Uuid,
    pub usage_record_id: i64,
    pub amount: Decimal,
    pub balance_before: Decimal,
    pub balance_after: Decimal,
    /// `None` for zero amounts: only queue/usage status is updated.
    pub transaction_id: Option<Uuid>,
}

/// Walks the balance cursor in input order over fenced, uncharged items.
pub(crate) fn plan_batch_charges(
    balance_before_batch: Decimal,
    items: &[(Uuid, i64, Decimal)],
    mut new_id: impl FnMut() -> Uuid,
) -> (Vec<PlannedCharge>, Decimal) {
    let mut cursor = balance_before_batch;
    let mut out = Vec::with_capacity(items.len());
    for &(queue_id, usage_record_id, amount) in items {
        if amount <= Decimal::ZERO {
            out.push(PlannedCharge {
                queue_id,
                usage_record_id,
                amount,
                balance_before: cursor,
                balance_after: cursor,
                transaction_id: None,
            });
            continue;
        }
        let before = cursor;
        cursor -= amount;
        out.push(PlannedCharge {
            queue_id,
            usage_record_id,
            amount,
            balance_before: before,
            balance_after: cursor,
            transaction_id: Some(new_id()),
        });
    }
    (out, cursor)
}

/// Filter batch items down to those that won BOTH the `usage_charge_queue` `(status='processing', lease_seq)`
/// fence AND the `usage_records` `charge_status != 'charged'` fence.
pub(crate) fn filter_fenced_chargeable_items(
    items: &[FencedChargeItem],
    fenced_queue_ids: &HashSet<Uuid>,
    newly_charged_usage: &HashMap<i64, Option<Uuid>>,
) -> Vec<(Uuid, i64, Decimal, Uuid)> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !fenced_queue_ids.contains(&item.queue_id) {
            continue;
        }
        if item.amount <= Decimal::ZERO {
            continue;
        }
        let Some(&raw_event_id) = newly_charged_usage.get(&item.usage_record_id) else {
            continue;
        };
        let event_id = ensure_charge_event_id(raw_event_id, item.usage_record_id);
        out.push((item.queue_id, item.usage_record_id, item.amount, event_id));
    }
    out
}

/// Set-based INSERT of 1 batch-level `transactions` row + per-event `ledger_entries` rows.
async fn insert_batch_charge_rows(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    account_id: Uuid,
    charged: &[PlannedCharge],
    event_ids: &[Uuid],
) -> Result<Option<Uuid>, CoreError> {
    let active: Vec<(&PlannedCharge, Uuid)> = charged
        .iter()
        .zip(event_ids.iter().copied())
        .filter(|(p, _)| p.transaction_id.is_some())
        .collect();
    let Some((first, _)) = active.first() else {
        return Ok(None);
    };
    let last = active.last().expect("non-empty active").0;
    let batch_tx_id = first.transaction_id.expect("filtered Some");
    let total_amount: Decimal = active.iter().map(|(p, _)| p.amount).sum();
    let batch_desc = format!("Batch charge ({} items)", active.len());
    let batch_ref_id = first.usage_record_id.to_string();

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
    .bind(total_amount)
    .bind(first.balance_before)
    .bind(last.balance_after)
    .bind(&batch_ref_id)
    .bind(&batch_desc)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    let active_events: Vec<Uuid> = active.iter().map(|(_, ev)| *ev).collect();
    let amounts: Vec<Decimal> = active.iter().map(|(p, _)| p.amount).collect();
    let befores: Vec<Decimal> = active.iter().map(|(p, _)| p.balance_before).collect();
    let afters: Vec<Decimal> = active.iter().map(|(p, _)| p.balance_after).collect();

    sqlx::query(
        r"INSERT INTO mazbri_billing.ledger_entries
           (tenant_id, interaction_event_id, entry_type, amount, direction, balance_before, balance_after, description)
           SELECT $1, u.ev, 'CHARGE', u.amount, 'DEBIT', u.bb, u.ba, NULL
           FROM UNNEST($2::uuid[], $3::numeric[], $4::numeric[], $5::numeric[])
                AS u(ev, amount, bb, ba)",
    )
    .bind(tenant_id)
    .bind(&active_events)
    .bind(&amounts)
    .bind(&befores)
    .bind(&afters)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;

    Ok(Some(batch_tx_id))
}

async fn fence_and_mark_batch_usage_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    items: &[FencedChargeItem],
) -> Result<(Vec<Uuid>, Vec<(Uuid, i64, Decimal, Uuid)>), CoreError> {
    let req_queue_ids: Vec<Uuid> = items.iter().map(|i| i.queue_id).collect();
    let req_lease_seqs: Vec<i64> = items.iter().map(|i| i.lease_seq).collect();
    let fenced_ids: Vec<Uuid> = sqlx::query_scalar(FENCE_BATCH_QUEUE_SQL)
        .bind(&req_queue_ids)
        .bind(&req_lease_seqs)
        .fetch_all(&mut **tx)
        .await
        .map_err(PgBillingRepository::map_error)?;
    let fenced_set: HashSet<Uuid> = fenced_ids.iter().copied().collect();
    if fenced_set.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut active_queue_ids = Vec::with_capacity(fenced_set.len());
    let mut active_usage_record_ids = Vec::with_capacity(fenced_set.len());
    let mut active_recorded_ats = Vec::with_capacity(fenced_set.len());
    let mut all_have_recorded_at = true;
    for item in items {
        if fenced_set.contains(&item.queue_id) && item.amount > Decimal::ZERO {
            active_queue_ids.push(item.queue_id);
            active_usage_record_ids.push(item.usage_record_id);
            match item.recorded_at {
                Some(ts) => active_recorded_ats.push(ts),
                None => all_have_recorded_at = false,
            }
        }
    }

    let mut newly_charged_usage: HashMap<i64, Option<Uuid>> = HashMap::new();
    if !active_queue_ids.is_empty() {
        let rows = if all_have_recorded_at && active_recorded_ats.len() == active_queue_ids.len() {
            let min_ts = *active_recorded_ats.iter().min().expect("non-empty");
            let max_ts = *active_recorded_ats.iter().max().expect("non-empty");
            sqlx::query(MARK_BATCH_USAGE_CHARGED_PRUNED_SQL)
                .bind(&active_queue_ids)
                .bind(&active_usage_record_ids)
                .bind(&active_recorded_ats)
                .bind(min_ts)
                .bind(max_ts)
                .fetch_all(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?
        } else {
            sqlx::query(MARK_BATCH_USAGE_CHARGED_SQL)
                .bind(&active_queue_ids)
                .bind(&active_usage_record_ids)
                .fetch_all(&mut **tx)
                .await
                .map_err(PgBillingRepository::map_error)?
        };
        for r in rows {
            newly_charged_usage.insert(r.get::<i64, _>("id"), r.get::<Option<Uuid>, _>("event_id"));
        }
    }

    Ok((
        fenced_ids,
        filter_fenced_chargeable_items(items, &fenced_set, &newly_charged_usage),
    ))
}

async fn complete_fenced_queue_rows_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    fenced_ids: &[Uuid],
    tx_by_queue_id: &HashMap<Uuid, Uuid>,
) -> Result<(), CoreError> {
    if fenced_ids.is_empty() {
        return Ok(());
    }
    let tx_ids: Vec<Option<Uuid>> = fenced_ids
        .iter()
        .map(|qid| tx_by_queue_id.get(qid).copied())
        .collect();
    sqlx::query(
        r"UPDATE usage_charge_queue q
           SET status = 'completed',
               processed_at = NOW(),
               transaction_id = COALESCE(u.tx, q.transaction_id)
           FROM UNNEST($1::uuid[], $2::uuid[]) AS u(id, tx)
           WHERE q.id = u.id",
    )
    .bind(fenced_ids)
    .bind(&tx_ids)
    .execute(&mut **tx)
    .await
    .map_err(PgBillingRepository::map_error)?;
    Ok(())
}

/// One-tenant batch charge in a single PG transaction:
/// 1. Locks & fences `usage_charge_queue` with `SELECT ... FOR UPDATE` (0 heap tuple writes).
/// 2. Transitions `usage_records` (`AND charge_status != 'charged'`) for fenced items and reads `event_id`.
/// 3. Sums and debits `tenant_accounts` ONLY for rows that won both fences.
/// 4. Writes `transactions` + `ledger_entries` and performs a single `UNNEST` `UPDATE usage_charge_queue`
///    marking all fenced rows `completed` with `transaction_id` at transaction end.
pub(crate) async fn deduct_and_record_batch(
    repo: &PgBillingRepository,
    tenant_id: Uuid,
    account_id: Uuid,
    items: &[FencedChargeItem],
) -> Result<DeductAndRecordResult, CoreError> {
    if items.is_empty() {
        return Ok(DeductAndRecordResult {
            transaction_id: Uuid::nil(),
            balance_before: Decimal::ZERO,
            balance_after: Decimal::ZERO,
            charged_items: 0,
        });
    }
    for item in items {
        validate_non_negative_debit_amount(item.amount)?;
    }

    let mut tx = repo
        .pool
        .begin()
        .await
        .map_err(PgBillingRepository::map_error)?;

    let (fenced_ids, chargeable) = fence_and_mark_batch_usage_in_tx(&mut tx, items).await?;
    let total: Decimal = chargeable.iter().map(|(_, _, a, _)| *a).sum();
    if total <= Decimal::ZERO {
        let empty_tx = HashMap::new();
        complete_fenced_queue_rows_in_tx(&mut tx, &fenced_ids, &empty_tx).await?;
        let bal = current_balance_in_tx(&mut tx, tenant_id).await?;
        tx.commit().await.map_err(PgBillingRepository::map_error)?;
        return Ok(DeductAndRecordResult {
            transaction_id: Uuid::nil(),
            balance_before: bal,
            balance_after: bal,
            charged_items: 0,
        });
    }

    let (balance_before_batch, balance_after_final) =
        debit_balance(&mut tx, tenant_id, total).await?;
    let plan_inputs: Vec<(Uuid, i64, Decimal)> = chargeable
        .iter()
        .map(|&(qid, rid, amt, _)| (qid, rid, amt))
        .collect();
    let event_ids: Vec<Uuid> = chargeable.iter().map(|&(_, _, _, ev)| ev).collect();
    let (plan, cursor) = plan_batch_charges(balance_before_batch, &plan_inputs, Uuid::now_v7);
    if cursor != balance_after_final {
        return Err(CoreError::Validation(format!(
            "batch balance cursor mismatch: cursor {cursor} != db {balance_after_final}"
        )));
    }

    let batch_tx_id =
        insert_batch_charge_rows(&mut tx, tenant_id, account_id, &plan, &event_ids).await?;

    let tx_by_queue_id: HashMap<Uuid, Uuid> = match batch_tx_id {
        Some(tid) => plan
            .iter()
            .filter(|p| p.transaction_id.is_some())
            .map(|p| (p.queue_id, tid))
            .collect(),
        None => HashMap::new(),
    };
    complete_fenced_queue_rows_in_tx(&mut tx, &fenced_ids, &tx_by_queue_id).await?;

    tx.commit().await.map_err(PgBillingRepository::map_error)?;
    Ok(DeductAndRecordResult {
        transaction_id: batch_tx_id.unwrap_or_else(Uuid::nil),
        balance_before: balance_before_batch,
        balance_after: balance_after_final,
        charged_items: plan.len(),
    })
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
    fn cursor_walks_in_order_and_skips_zero() {
        let q = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let items = [
            (q[0], 1, d("0.001")),
            (q[1], 2, d("0")),
            (q[2], 3, d("0.002")),
        ];
        let mut n = 0u128;
        let (plan, cursor) = plan_batch_charges(d("10"), &items, || {
            n += 1;
            Uuid::from_u128(n)
        });
        assert_eq!(cursor, d("9.997"));
        assert_eq!(plan[0].balance_before, d("10"));
        assert_eq!(plan[0].balance_after, d("9.999"));
        assert_eq!(plan[1].transaction_id, None);
        assert_eq!(plan[1].balance_before, d("9.999"));
        assert_eq!(plan[2].balance_before, d("9.999"));
        assert_eq!(plan[2].balance_after, d("9.997"));
        assert_eq!(plan[2].transaction_id, Some(Uuid::from_u128(2)));
    }

    #[test]
    fn chain_is_contiguous_at_micro_precision() {
        let items: Vec<_> = (0..500)
            .map(|i| (Uuid::new_v4(), i, d("0.000040")))
            .collect();
        let (plan, cursor) = plan_batch_charges(d("100.000123"), &items, Uuid::new_v4);
        for w in plan.windows(2) {
            assert_eq!(w[0].balance_after, w[1].balance_before);
        }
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
    fn lease_fencing_filters_out_stale_queue_and_already_charged_usage() {
        let q1 = Uuid::new_v4();
        let q2_stale = Uuid::new_v4();
        let q3_already_charged = Uuid::new_v4();
        let ev1 = Uuid::new_v4();

        let items = [
            FencedChargeItem {
                queue_id: q1,
                lease_seq: 2,
                usage_record_id: 101,
                amount: d("0.001000"),
                recorded_at: None,
            },
            FencedChargeItem {
                queue_id: q2_stale,
                lease_seq: 1,
                usage_record_id: 102,
                amount: d("0.002000"),
                recorded_at: None,
            },
            FencedChargeItem {
                queue_id: q3_already_charged,
                lease_seq: 1,
                usage_record_id: 103,
                amount: d("0.003000"),
                recorded_at: None,
            },
        ];

        // q2_stale failed queue fence; q3 passed queue fence but usage_record 103 was already 'charged'
        let fenced_queues = HashSet::from([q1, q3_already_charged]);
        let newly_charged_usage = HashMap::from([(101_i64, Some(ev1))]);

        let chargeable =
            filter_fenced_chargeable_items(&items, &fenced_queues, &newly_charged_usage);
        assert_eq!(chargeable.len(), 1);
        assert_eq!(chargeable[0], (q1, 101, d("0.001000"), ev1));
    }

    #[test]
    fn fencing_and_bill_sql_invariants() {
        assert!(
            FENCE_SINGLE_QUEUE_SQL
                .contains("WHERE id = $1 AND status = 'processing' AND lease_seq = $2")
        );
        assert!(
            FENCE_BATCH_QUEUE_SQL
                .contains("WHERE q.id = u.id AND q.status = 'processing' AND q.lease_seq = u.seq")
        );
        assert!(MARK_SINGLE_USAGE_CHARGED_SQL.contains("charge_status != 'charged'"));
        assert!(MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL.contains("r.recorded_at >= $3"));
        assert!(MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL.contains("r.recorded_at <= $4"));
        assert!(!MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL.contains("$3 IS NULL"));
        assert!(!MARK_SINGLE_USAGE_CHARGED_PRUNED_SQL.contains("$4 IS NULL"));
        assert!(MARK_BATCH_USAGE_CHARGED_SQL.contains("r.charge_status != 'charged'"));
        assert!(MARK_BATCH_USAGE_CHARGED_PRUNED_SQL.contains("r.recorded_at >= $4"));
        assert!(MARK_BATCH_USAGE_CHARGED_PRUNED_SQL.contains("r.recorded_at <= $5"));
        assert!(!MARK_BATCH_USAGE_CHARGED_PRUNED_SQL.contains("$4 IS NULL"));
        assert!(!MARK_BATCH_USAGE_CHARGED_PRUNED_SQL.contains("$5 IS NULL"));
        assert!(DIRECT_CHARGE_LOCK_ACCOUNT_SQL.contains("FOR NO KEY UPDATE"));
        assert!(
            DIRECT_CHARGE_PREQUERY_USAGE_SQL.contains("recorded_at >= $2 AND recorded_at <= $3")
        );
        assert!(DIRECT_CHARGE_INSERT_USAGE_SQL.contains("'charged', NULL::uuid, NOW()"));
        assert!(DIRECT_CHARGE_UPDATE_EXISTING_USAGE_SQL.contains("r.charge_queue_id IS NULL"));
        for sql in [BILL_USAGE_TOTALS_SQL, BILL_SNAPSHOT_ITEMS_SQL] {
            assert!(sql.contains("charge_status = 'charged'"));
            assert!(sql.contains("billable_amount > 0"));
            assert!(sql.contains("recorded_at >= $2"));
            assert!(sql.contains("recorded_at < $3"));
            assert!(!sql.contains("recorded_at <="));
            assert!(!sql.contains("response_status < 400"));
        }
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

        let ledger_cnt: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries WHERE event_id IN ($1, $2)")
                .bind(first_event_id)
                .bind(second_event_id)
                .fetch_one(&pool)
                .await
                .expect("ledger_cnt");
        assert_eq!(
            ledger_cnt, 2,
            "each overlapping event_id must produce exactly one ledger entry"
        );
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
}
