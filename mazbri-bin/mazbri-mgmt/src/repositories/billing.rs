use chrono::{DateTime, Utc};
use mazbri_billing::rollup::{
    DEFAULT_USAGE_RECORDS_RETENTION_DAYS, ensure_usage_records_in_retention,
};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgPool, QueryBuilder, Row};

/// 计费明细查询错误：区分保留期超界（400 校验错误）与底层数据库故障（500）。
#[derive(Debug)]
pub enum UsageQueryError {
    RetentionExceeded(String),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for UsageQueryError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

impl std::fmt::Display for UsageQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RetentionExceeded(msg) => f.write_str(msg),
            Self::Database(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for UsageQueryError {}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BillRow {
    pub id: uuid::Uuid,
    pub tenant_id: Option<uuid::Uuid>,
    pub tenant_name: String,
    pub tenant_code: String,
    pub bill_kind: String,
    pub party_type: String,
    pub party_id: Option<uuid::Uuid>,
    pub party_code: String,
    pub party_name: String,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    pub status: String,
    pub subtotal: Decimal,
    pub total: Decimal,
    pub currency: String,
    pub total_calls: i64,
    pub total_data_bytes: i64,
    pub due_date: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub paid_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Clone, Serialize)]
pub struct BillLineItemRow {
    pub item_id: String,
    pub description: String,
    pub quantity: i64,
    pub total_units: i64,
    pub unit_price: Decimal,
    pub total: Decimal,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AccountRow {
    pub id: uuid::Uuid,
    pub tenant_id: uuid::Uuid,
    pub status: String,
    pub balance: Decimal,
    pub credit_limit: Decimal,
    pub available_balance: Decimal,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
macro_rules! bill_columns {
    () => {
        "b.id, b.tenant_id, \
         b.party_name AS tenant_name, \
         b.party_code AS tenant_code, \
         b.bill_kind, \
         b.party_type, \
         b.party_id, \
         b.party_code, \
         b.party_name, \
         b.billing_period_start AS period_start, \
         b.billing_period_end AS period_end, \
         b.status, \
         b.base_amount AS subtotal, \
         b.total_amount AS total, \
         'CNY'::text AS currency, \
         b.total_calls, \
         b.total_data_bytes, \
         (b.billing_period_end + INTERVAL '15 days') AS due_date, \
         b.created_at, \
         b.updated_at, \
         b.paid_at"
    };
}
fn map_bill_row(row: &sqlx::postgres::PgRow) -> BillRow {
    BillRow {
        id: row.get("id"),
        tenant_id: row.get("tenant_id"),
        tenant_name: row.get("tenant_name"),
        tenant_code: row.get("tenant_code"),
        bill_kind: row.get("bill_kind"),
        party_type: row.get("party_type"),
        party_id: row.get("party_id"),
        party_code: row.get("party_code"),
        party_name: row.get("party_name"),
        period_start: row.get("period_start"),
        period_end: row.get("period_end"),
        status: row.get("status"),
        subtotal: row.get("subtotal"),
        total: row.get("total"),
        currency: row.get("currency"),
        total_calls: row.get("total_calls"),
        total_data_bytes: row.get("total_data_bytes"),
        due_date: row.get("due_date"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        paid_at: row.get("paid_at"),
    }
}
fn push_bill_search_clause(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    pattern: &str,
    matched_tenant_ids: &[uuid::Uuid],
) {
    // Customer bills often leave party_name/code empty; list UI shows enriched
    // tenant name from platform DB. Match party fields + bill meta + resolved tenants.
    let pat = pattern.to_string();
    builder.push(" AND (b.id::text ILIKE ");
    builder.push_bind(pat.clone());
    builder.push(" ESCAPE '\\' OR COALESCE(b.tenant_id::text, '') ILIKE ");
    builder.push_bind(pat.clone());
    builder.push(" ESCAPE '\\' OR b.party_name ILIKE ");
    builder.push_bind(pat.clone());
    builder.push(" ESCAPE '\\' OR b.party_code ILIKE ");
    builder.push_bind(pat.clone());
    builder.push(" ESCAPE '\\' OR b.bill_kind ILIKE ");
    builder.push_bind(pat.clone());
    builder.push(" ESCAPE '\\' OR b.status ILIKE ");
    builder.push_bind(pat);
    builder.push(" ESCAPE '\\'");
    if !matched_tenant_ids.is_empty() {
        builder.push(" OR b.tenant_id = ANY(");
        builder.push_bind(matched_tenant_ids.to_vec());
        builder.push(")");
    }
    builder.push(")");
}

fn push_bill_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    tenant_id: Option<uuid::Uuid>,
    search: Option<&str>,
    matched_tenant_ids: &[uuid::Uuid],
    status: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(id) = tenant_id {
        builder.push(" AND b.tenant_id = ");
        builder.push_bind(id);
    }
    if let Some(pattern) = search {
        push_bill_search_clause(builder, pattern, matched_tenant_ids);
    }
    if let Some(s) = status {
        builder.push(" AND b.status = ");
        builder.push_bind(s.to_string());
    }
    crate::list_query::apply_pg_filters(builder, filters)
}

/// `list_bills` 的查询条件。
pub struct ListBillsQuery<'a> {
    pub tenant_id: Option<uuid::Uuid>,
    pub search: Option<&'a str>,
    pub matched_tenant_ids: &'a [uuid::Uuid],
    pub status: Option<&'a str>,
    pub filters: &'a [crate::list_query::ValidatedFilter],
    pub limit: i64,
    pub offset: i64,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bills(
    pool: &PgPool,
    params: ListBillsQuery<'_>,
) -> Result<Vec<BillRow>, sqlx::Error> {
    let ListBillsQuery {
        tenant_id,
        search,
        matched_tenant_ids,
        status,
        filters,
        limit,
        offset,
    } = params;
    let mut builder: QueryBuilder<_> = QueryBuilder::new(concat!(
        "SELECT ",
        bill_columns!(),
        " FROM bills b WHERE 1=1"
    ));
    push_bill_scope(
        &mut builder,
        tenant_id,
        search,
        matched_tenant_ids,
        status,
        filters,
    )
    .map_err(|e| sqlx::Error::Protocol(e.message))?;
    builder.push(" ORDER BY b.created_at DESC, b.id DESC LIMIT ");
    builder.push_bind(limit);
    builder.push(" OFFSET ");
    builder.push_bind(offset);
    let rows = builder.build().fetch_all(pool).await?;
    Ok(rows.iter().map(map_bill_row).collect())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_bills(
    pool: &PgPool,
    tenant_id: Option<uuid::Uuid>,
    search: Option<&str>,
    matched_tenant_ids: &[uuid::Uuid],
    status: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<i64, sqlx::Error> {
    let mut builder: QueryBuilder<_> = QueryBuilder::new("SELECT COUNT(*) FROM bills b WHERE 1=1");
    push_bill_scope(
        &mut builder,
        tenant_id,
        search,
        matched_tenant_ids,
        status,
        filters,
    )
    .map_err(|e| sqlx::Error::Protocol(e.message))?;
    let row = builder.build().fetch_one(pool).await?;
    Ok(row.get(0))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_bill(pool: &PgPool, bill_id: uuid::Uuid) -> Result<Option<BillRow>, sqlx::Error> {
    let row = sqlx::query(concat!(
        "SELECT ",
        bill_columns!(),
        " FROM bills b WHERE b.id = $1"
    ))
    .bind(bill_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(map_bill_row))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_bill(
    pool: &PgPool,
    bill_id: uuid::Uuid,
) -> Result<Option<uuid::Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, uuid::Uuid>(
        "DELETE FROM bills WHERE id = $1 AND status IN ('pending', 'cancelled') RETURNING id",
    )
    .bind(bill_id)
    .fetch_optional(pool)
    .await
}
/// Returns true if a row was updated (CAS on `expected_status`).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_bill_status(
    pool: &PgPool,
    bill_id: uuid::Uuid,
    status: &str,
    expected_status: &str,
    paid_at: Option<DateTime<Utc>>,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE bills
         SET status = $2,
             paid_at = $4,
             updated_at = NOW()
         WHERE id = $1 AND status = $3",
    )
    .bind(bill_id)
    .bind(status)
    .bind(expected_status)
    .bind(paid_at)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bill_items(
    pool: &PgPool,
    bill: &BillRow,
) -> Result<Vec<BillLineItemRow>, UsageQueryError> {
    list_bill_items_with_retention(pool, bill, DEFAULT_USAGE_RECORDS_RETENTION_DAYS).await
}

/// # Errors
///
/// 数据库失败或无快照账单需回读的 `usage_records` 残差早于保留期下界时返回错误。
pub async fn list_bill_items_with_retention(
    pool: &PgPool,
    bill: &BillRow,
    retention_days: i32,
) -> Result<Vec<BillLineItemRow>, UsageQueryError> {
    let snapshot_rows = sqlx::query(
        "SELECT item_key, description, quantity, total_units, unit_price, total
         FROM bill_items
         WHERE bill_id = $1
         ORDER BY id ASC",
    )
    .bind(bill.id)
    .fetch_all(pool)
    .await?;
    if !snapshot_rows.is_empty() {
        return Ok(snapshot_rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| BillLineItemRow {
                item_id: row
                    .get::<String, _>("item_key")
                    .if_empty(format!("item-{}", index + 1)),
                description: row.get("description"),
                quantity: row.get("quantity"),
                total_units: row.get("total_units"),
                unit_price: row.get("unit_price"),
                total: row.get("total"),
            })
            .collect());
    }
    if bill.bill_kind == "upstream" {
        return Ok(Vec::new());
    }
    let Some(tenant_id) = bill.tenant_id else {
        return Ok(Vec::new());
    };
    query_bill_items_from_usage_hybrid(
        pool,
        tenant_id,
        bill.period_start,
        bill.period_end,
        retention_days,
    )
    .await
}
const BILL_ITEMS_ROLLUP_UNION_SQL: &str = "SELECT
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

const BILL_ITEMS_RAW_RESIDUAL_SQL: &str = "SELECT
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

async fn query_bill_items_from_usage_hybrid(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    retention_days: i32,
) -> Result<Vec<BillLineItemRow>, UsageQueryError> {
    let wm = mazbri_billing::rollup::load_rollup_watermark(
        pool,
        mazbri_billing::rollup::USAGE_HOURLY_ROLLUP_WATERMARK,
    )
    .await?;
    let split = mazbri_billing::rollup::split_hourly_window(period_start, period_end, wm);
    let mut merged: std::collections::HashMap<String, (i64, i64, Option<Decimal>, Decimal)> =
        std::collections::HashMap::new();
    let mut fold_rows = |rows: Vec<sqlx::postgres::PgRow>| {
        for row in rows {
            let ep: String = row.get("api_endpoint");
            let entry = merged.entry(ep).or_insert((0, 0, None, Decimal::ZERO));
            entry.0 += row.get::<i64, _>("quantity");
            entry.1 += row.get::<i64, _>("total_units");
            if let Some(p) = row.get::<Option<Decimal>, _>("unit_price") {
                entry.2 = Some(entry.2.map_or(p, |cur| cur.min(p)));
            }
            entry.3 += row.get::<Decimal, _>("total");
        }
    };
    if let Some((rs, re)) = split.rollup_range {
        let rows = sqlx::query(BILL_ITEMS_ROLLUP_UNION_SQL)
            .bind(tenant_id)
            .bind(rs)
            .bind(re)
            .fetch_all(pool)
            .await?;
        fold_rows(rows);
    }
    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "账单明细残差查询")
            .map_err(UsageQueryError::RetentionExceeded)?;
        let rows = sqlx::query(BILL_ITEMS_RAW_RESIDUAL_SQL)
            .bind(tenant_id)
            .bind(start)
            .bind(end)
            .fetch_all(pool)
            .await?;
        fold_rows(rows);
    }
    let mut ordered: Vec<(String, i64, i64, Option<Decimal>, Decimal)> = merged
        .into_iter()
        .map(|(ep, (q, u, p, t))| (ep, q, u, p, t))
        .collect();
    ordered.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
    Ok(ordered
        .into_iter()
        .enumerate()
        .map(
            |(index, (description, quantity, total_units, unit_price, total))| BillLineItemRow {
                item_id: format!("item-{}", index + 1),
                description,
                quantity,
                total_units,
                unit_price: unit_price.unwrap_or(Decimal::ZERO),
                total,
            },
        )
        .collect())
}

trait EmptyFallback {
    fn if_empty(self, fallback: String) -> String;
}
impl EmptyFallback for String {
    fn if_empty(self, fallback: String) -> String {
        if self.is_empty() { fallback } else { self }
    }
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_accounts(
    pool: &PgPool,
    tenant_id: Option<uuid::Uuid>,
    status: Option<&str>,
    cursor_created_at: Option<DateTime<Utc>>,
    cursor_id: Option<uuid::Uuid>,
    limit: i64,
) -> Result<Vec<AccountRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, tenant_id, status, balance, credit_limit, available_balance, created_at, updated_at \
         FROM tenant_accounts \
         WHERE ($1::uuid IS NULL OR tenant_id = $1) \
           AND ($2::text IS NULL OR status = $2) \
           AND ($3::timestamptz IS NULL OR (created_at, id) < ($3, $4)) \
         ORDER BY created_at DESC, id DESC \
         LIMIT $5",
    )
    .bind(tenant_id)
    .bind(status)
    .bind(cursor_created_at)
    .bind(cursor_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct UpstreamHourlySettlementRow {
    pub id: uuid::Uuid,
    pub window_start: DateTime<Utc>,
    pub supplier_code: String,
    pub channel_code: String,
    pub total_calls: i64,
    pub successful_calls: i64,
    pub failed_calls: i64,
    pub total_bytes: i64,
    pub unit_price: Decimal,
    pub settlement_amount: Decimal,
    pub created_at: DateTime<Utc>,
}

pub struct UpsertHourlySettlementParams<'a> {
    pub window_start: DateTime<Utc>,
    pub supplier_code: &'a str,
    pub channel_code: &'a str,
    pub total_calls: i64,
    pub successful_calls: i64,
    pub failed_calls: i64,
    pub total_bytes: i64,
    pub unit_price: Decimal,
    pub settlement_amount: Decimal,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn upsert_hourly_settlement(
    pool: &PgPool,
    params: UpsertHourlySettlementParams<'_>,
) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO upstream_hourly_settlements (
            window_start, supplier_code, channel_code,
            total_calls, successful_calls, failed_calls, total_bytes,
            unit_price, settlement_amount
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        ON CONFLICT (window_start, supplier_code, channel_code) DO UPDATE SET
            total_calls = EXCLUDED.total_calls,
            successful_calls = EXCLUDED.successful_calls,
            failed_calls = EXCLUDED.failed_calls,
            total_bytes = EXCLUDED.total_bytes,
            unit_price = EXCLUDED.unit_price,
            settlement_amount = EXCLUDED.settlement_amount
        RETURNING id",
    )
    .bind(params.window_start)
    .bind(params.supplier_code)
    .bind(params.channel_code)
    .bind(params.total_calls)
    .bind(params.successful_calls)
    .bind(params.failed_calls)
    .bind(params.total_bytes)
    .bind(params.unit_price)
    .bind(params.settlement_amount)
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BillingAdjustmentRow {
    pub id: uuid::Uuid,
    pub bill_id: Option<uuid::Uuid>,
    pub tenant_id: Option<uuid::Uuid>,
    pub adjustment_type: String,
    pub amount: Decimal,
    pub reason: String,
    pub reference_period_start: DateTime<Utc>,
    pub reference_period_end: DateTime<Utc>,
    pub status: String,
    pub operator_id: Option<uuid::Uuid>,
    pub created_at: DateTime<Utc>,
}

pub struct InsertBillingAdjustmentParams<'a> {
    pub bill_id: Option<uuid::Uuid>,
    pub tenant_id: Option<uuid::Uuid>,
    pub adjustment_type: &'a str,
    pub amount: Decimal,
    pub reason: &'a str,
    pub reference_period_start: DateTime<Utc>,
    pub reference_period_end: DateTime<Utc>,
    pub status: &'a str,
    pub operator_id: Option<uuid::Uuid>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn insert_billing_adjustment(
    pool: &PgPool,
    params: InsertBillingAdjustmentParams<'_>,
) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO billing_adjustments (
            bill_id, tenant_id, adjustment_type, amount, reason,
            reference_period_start, reference_period_end, status, operator_id
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        RETURNING id",
    )
    .bind(params.bill_id)
    .bind(params.tenant_id)
    .bind(params.adjustment_type)
    .bind(params.amount)
    .bind(params.reason)
    .bind(params.reference_period_start)
    .bind(params.reference_period_end)
    .bind(params.status)
    .bind(params.operator_id)
    .fetch_one(pool)
    .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_billing_adjustments_for_bill(
    pool: &PgPool,
    bill_id: uuid::Uuid,
) -> Result<Vec<BillingAdjustmentRow>, sqlx::Error> {
    sqlx::query_as::<_, BillingAdjustmentRow>(
        "SELECT id, bill_id, tenant_id, adjustment_type, amount, reason,
                reference_period_start, reference_period_end, status, operator_id, created_at
         FROM billing_adjustments
         WHERE bill_id = $1
         ORDER BY created_at DESC",
    )
    .bind(bill_id)
    .fetch_all(pool)
    .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_billing_adjustment(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<BillingAdjustmentRow>, sqlx::Error> {
    sqlx::query_as::<_, BillingAdjustmentRow>(
        "SELECT id, bill_id, tenant_id, adjustment_type, amount, reason,
                reference_period_start, reference_period_end, status, operator_id, created_at
         FROM billing_adjustments
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn void_billing_adjustment(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<BillingAdjustmentRow>, sqlx::Error> {
    sqlx::query_as::<_, BillingAdjustmentRow>(
        "UPDATE billing_adjustments
         SET status = 'void'
         WHERE id = $1 AND status = 'posted'
         RETURNING id, bill_id, tenant_id, adjustment_type, amount, reason,
                   reference_period_start, reference_period_end, status, operator_id, created_at",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub struct ListBillingAdjustmentsParams<'a> {
    pub bill_id: Option<uuid::Uuid>,
    pub tenant_id: Option<uuid::Uuid>,
    pub status: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_billing_adjustments(
    pool: &PgPool,
    params: &ListBillingAdjustmentsParams<'_>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM billing_adjustments
         WHERE ($1::uuid IS NULL OR bill_id = $1)
           AND ($2::uuid IS NULL OR tenant_id = $2)
           AND ($3::text IS NULL OR status = $3)",
    )
    .bind(params.bill_id)
    .bind(params.tenant_id)
    .bind(params.status)
    .fetch_one(pool)
    .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_billing_adjustments(
    pool: &PgPool,
    params: ListBillingAdjustmentsParams<'_>,
) -> Result<Vec<BillingAdjustmentRow>, sqlx::Error> {
    sqlx::query_as::<_, BillingAdjustmentRow>(
        "SELECT id, bill_id, tenant_id, adjustment_type, amount, reason,
                reference_period_start, reference_period_end, status, operator_id, created_at
         FROM billing_adjustments
         WHERE ($1::uuid IS NULL OR bill_id = $1)
           AND ($2::uuid IS NULL OR tenant_id = $2)
           AND ($3::text IS NULL OR status = $3)
         ORDER BY created_at DESC
         LIMIT $4 OFFSET $5",
    )
    .bind(params.bill_id)
    .bind(params.tenant_id)
    .bind(params.status)
    .bind(params.limit)
    .bind(params.offset)
    .fetch_all(pool)
    .await
}

/// 最近一次账单生成时间（`bills.created_at` 最大值）。
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn last_bill_generated_at(pool: &PgPool) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar("SELECT MAX(created_at) FROM bills")
        .fetch_one(pool)
        .await
}

/// 尚未被任何未取消账单账期覆盖的应计用量合计（限制近 2 个自然月分区下界）。
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn unbilled_usage_amount(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Decimal, UsageQueryError> {
    unbilled_usage_amount_with_retention(pool, since, DEFAULT_USAGE_RECORDS_RETENTION_DAYS).await
}

/// 尚未被任何未取消账单账期覆盖的应计用量合计（显式传入 `usage_records` 保留天数执行超期守卫）。
///
const UNBILLED_ROLLUP_UNION_SQL: &str = "SELECT COALESCE(SUM(r.revenue), 0)::numeric
     FROM (
         SELECT tenant_id, bucket_hour, revenue
         FROM usage_hourly_rollup
         WHERE bucket_hour >= $1
           AND billable_call_count > 0
         UNION ALL
         SELECT tenant_id, bucket_hour, revenue
         FROM usage_rollup_delta
         WHERE bucket_hour >= $1
           AND billable_call_count > 0
     ) r
     WHERE NOT EXISTS (
           SELECT 1 FROM bills b
           WHERE b.tenant_id = r.tenant_id
             AND b.bill_kind = 'customer'
             AND b.status <> 'cancelled'
             AND b.billing_period_end > r.bucket_hour
             AND b.billing_period_start < r.bucket_hour + INTERVAL '1 hour'
       )";

const UNBILLED_BOUNDARY_REMAINDER_SQL: &str = "SELECT COALESCE(SUM(ur.billable_amount), 0)::numeric
     FROM usage_records ur
     WHERE ur.tenant_id = $1
       AND ur.recorded_at >= $2
       AND ur.recorded_at < $3
       AND ur.charge_status = 'charged'
       AND ur.billable_amount > 0
       AND NOT EXISTS (
           SELECT 1 FROM bills b
           WHERE b.tenant_id = ur.tenant_id
             AND b.bill_kind = 'customer'
             AND b.status <> 'cancelled'
             AND ur.recorded_at >= b.billing_period_start
             AND ur.recorded_at < b.billing_period_end
       )";

/// # Errors
///
/// 数据库失败或需回读 `usage_records` 时早于保留期下界返回错误。
pub async fn unbilled_usage_amount_with_retention(
    pool: &PgPool,
    since: DateTime<Utc>,
    retention_days: i32,
) -> Result<Decimal, UsageQueryError> {
    let now = Utc::now();
    let wm = mazbri_billing::rollup::load_rollup_watermark(
        pool,
        mazbri_billing::rollup::USAGE_HOURLY_ROLLUP_WATERMARK,
    )
    .await?;
    let Some(wm_ts) = wm else {
        ensure_usage_records_in_retention(since, now, retention_days, "未出账用量回退扫描")
            .map_err(UsageQueryError::RetentionExceeded)?;
        return Ok(unbilled_usage_raw_range(pool, since, None).await?);
    };

    let cov_hour = since.max(mazbri_billing::rollup::ceil_utc_hour(wm_ts));
    let mut total = Decimal::ZERO;
    if since < cov_hour {
        ensure_usage_records_in_retention(since, now, retention_days, "未出账用量水位前残差")
            .map_err(UsageQueryError::RetentionExceeded)?;
        total += unbilled_usage_raw_range(pool, since, Some(cov_hour)).await?;
    }

    let rollup_unbilled: Decimal = sqlx::query_scalar(UNBILLED_ROLLUP_UNION_SQL)
        .bind(cov_hour)
        .fetch_one(pool)
        .await?;
    total += rollup_unbilled;

    let sub_hour_bills: Vec<(uuid::Uuid, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT DISTINCT b.tenant_id, b.billing_period_start, b.billing_period_end
         FROM bills b
         WHERE b.bill_kind = 'customer'
           AND b.status <> 'cancelled'
           AND b.tenant_id IS NOT NULL
           AND b.billing_period_end > $1
           AND (
               b.billing_period_start <> date_trunc('hour', b.billing_period_start)
               OR b.billing_period_end <> date_trunc('hour', b.billing_period_end)
           )",
    )
    .bind(cov_hour)
    .fetch_all(pool)
    .await?;

    let mut boundary_buckets = std::collections::BTreeSet::new();
    for (tid, b_start, b_end) in sub_hour_bills {
        let start_floor = mazbri_billing::rollup::floor_utc_hour(b_start);
        if start_floor != b_start && start_floor >= cov_hour {
            boundary_buckets.insert((tid, start_floor));
        }
        let end_floor = mazbri_billing::rollup::floor_utc_hour(b_end);
        if end_floor != b_end && end_floor >= cov_hour {
            boundary_buckets.insert((tid, end_floor));
        }
    }

    for (tid, b_hour) in boundary_buckets {
        ensure_usage_records_in_retention(b_hour, now, retention_days, "未出账非整点账单边界残差")
            .map_err(UsageQueryError::RetentionExceeded)?;
        let b_end = b_hour + chrono::Duration::hours(1);
        let remainder: Decimal = sqlx::query_scalar(UNBILLED_BOUNDARY_REMAINDER_SQL)
            .bind(tid)
            .bind(b_hour)
            .bind(b_end)
            .fetch_one(pool)
            .await?;
        total += remainder;
    }

    Ok(total)
}

async fn unbilled_usage_raw_range(
    pool: &PgPool,
    since: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
) -> Result<Decimal, sqlx::Error> {
    if let Some(end_ts) = until {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(ur.billable_amount), 0)::numeric
             FROM usage_records ur
             WHERE ur.recorded_at >= $1
               AND ur.recorded_at < $2
               AND ur.charge_status = 'charged'
               AND ur.billable_amount > 0
               AND NOT EXISTS (
                   SELECT 1 FROM bills b
                   WHERE b.tenant_id = ur.tenant_id
                     AND b.bill_kind = 'customer'
                     AND b.status <> 'cancelled'
                     AND ur.recorded_at >= b.billing_period_start
                     AND ur.recorded_at < b.billing_period_end
               )",
        )
        .bind(since)
        .bind(end_ts)
        .fetch_one(pool)
        .await
    } else {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(ur.billable_amount), 0)::numeric
             FROM usage_records ur
             WHERE ur.recorded_at >= $1
               AND ur.charge_status = 'charged'
               AND ur.billable_amount > 0
               AND NOT EXISTS (
                   SELECT 1 FROM bills b
                   WHERE b.tenant_id = ur.tenant_id
                     AND b.bill_kind = 'customer'
                     AND b.status <> 'cancelled'
                     AND ur.recorded_at >= b.billing_period_start
                     AND ur.recorded_at < b.billing_period_end
               )",
        )
        .bind(since)
        .fetch_one(pool)
        .await
    }
}

/// Sum of charged billable amounts in `usage_records` for a half-open `[day_start, day_end)` window.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_usage_billable_amount(
    pool: &PgPool,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
) -> Result<Decimal, UsageQueryError> {
    sum_usage_billable_amount_scoped(pool, day_start, day_end, None, None).await
}

/// Scoped sum of charged billable amounts in `usage_records` for `[day_start, day_end)`.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_usage_billable_amount_scoped(
    pool: &PgPool,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<&str>,
) -> Result<Decimal, UsageQueryError> {
    let mut conn = pool.acquire().await?;
    sum_usage_billable_amount_on_conn(&mut conn, day_start, day_end, tenant_id, product_id).await
}

/// Snapshot-consistent variant of [`sum_usage_billable_amount_scoped`] bound to an active connection/transaction.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_usage_billable_amount_on_conn(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<&str>,
) -> Result<Decimal, UsageQueryError> {
    sum_usage_billable_amount_on_conn_with_retention(
        conn,
        day_start,
        day_end,
        tenant_id,
        product_id,
        DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
    )
    .await
}

/// Snapshot-consistent variant with explicit `usage_records` retention days guard.
///
const ROLLUP_REVENUE_ALL_SQL: &str = "SELECT COALESCE(SUM(revenue), 0)::numeric
     FROM (
         SELECT revenue FROM usage_hourly_rollup
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
         UNION ALL
         SELECT revenue FROM usage_rollup_delta
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
     ) combined";

const ROLLUP_REVENUE_BY_TENANT_SQL: &str = "SELECT COALESCE(SUM(revenue), 0)::numeric
     FROM (
         SELECT revenue FROM usage_hourly_rollup
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
         UNION ALL
         SELECT revenue FROM usage_rollup_delta
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
     ) combined";

const ROLLUP_REVENUE_BY_PRODUCT_SQL: &str = "SELECT COALESCE(SUM(revenue), 0)::numeric
     FROM (
         SELECT revenue FROM usage_hourly_rollup
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $3
         UNION ALL
         SELECT revenue FROM usage_rollup_delta
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $3
     ) combined";

const ROLLUP_REVENUE_BY_TENANT_PRODUCT_SQL: &str = "SELECT COALESCE(SUM(revenue), 0)::numeric
     FROM (
         SELECT revenue FROM usage_hourly_rollup
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $4
         UNION ALL
         SELECT revenue FROM usage_rollup_delta
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $4
     ) combined";

/// # Errors
///
/// 数据库失败或非整点残差早于保留期下界时返回错误。
pub async fn sum_usage_billable_amount_on_conn_with_retention(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<&str>,
    retention_days: i32,
) -> Result<Decimal, UsageQueryError> {
    let wm = mazbri_billing::rollup::load_rollup_watermark(
        &mut *conn,
        mazbri_billing::rollup::USAGE_HOURLY_ROLLUP_WATERMARK,
    )
    .await?;
    let split = mazbri_billing::rollup::split_hourly_window(day_start, day_end, wm);
    let mut total = Decimal::ZERO;

    if let Some((rs, re)) = split.rollup_range {
        let rollup_sum: Decimal = match (tenant_id, product_id) {
            (None, None) => {
                sqlx::query_scalar(ROLLUP_REVENUE_ALL_SQL)
                    .bind(rs)
                    .bind(re)
                    .fetch_one(&mut *conn)
                    .await?
            }
            (Some(tid), None) => {
                sqlx::query_scalar(ROLLUP_REVENUE_BY_TENANT_SQL)
                    .bind(rs)
                    .bind(re)
                    .bind(tid)
                    .fetch_one(&mut *conn)
                    .await?
            }
            (None, Some(pid)) => {
                sqlx::query_scalar(ROLLUP_REVENUE_BY_PRODUCT_SQL)
                    .bind(rs)
                    .bind(re)
                    .bind(pid)
                    .fetch_one(&mut *conn)
                    .await?
            }
            (Some(tid), Some(pid)) => {
                sqlx::query_scalar(ROLLUP_REVENUE_BY_TENANT_PRODUCT_SQL)
                    .bind(rs)
                    .bind(re)
                    .bind(tid)
                    .bind(pid)
                    .fetch_one(&mut *conn)
                    .await?
            }
        };
        total += rollup_sum;
    }

    let now = Utc::now();
    for (start, end) in split.residuals() {
        ensure_usage_records_in_retention(start, now, retention_days, "计费金额残差汇总")
            .map_err(UsageQueryError::RetentionExceeded)?;
        let raw_sum: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(billable_amount), 0)::numeric
             FROM usage_records
             WHERE recorded_at >= $1
               AND recorded_at < $2
               AND charge_status = 'charged'
               AND billable_amount > 0
               AND ($3::uuid IS NULL OR tenant_id = $3)
               AND ($4::text IS NULL OR product_id = $4)",
        )
        .bind(start)
        .bind(end)
        .bind(tenant_id)
        .bind(product_id)
        .fetch_one(&mut *conn)
        .await?;
        total += raw_sum;
    }

    Ok(total)
}

/// Account-level sum of `ledger_entries.amount` (`entry_type = 'CHARGE'`) in `[day_start, day_end)`.
/// Covered by `idx_ledger_entries_type_created` / `idx_ledger_entries_tenant_created` Index-Only Scans.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_ledger_charge_amount_on_conn(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
) -> Result<Decimal, sqlx::Error> {
    match tenant_id {
        None => {
            sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount), 0)::numeric
                 FROM ledger_entries
                 WHERE entry_type = 'CHARGE'
                   AND created_at >= $1
                   AND created_at < $2",
            )
            .bind(day_start)
            .bind(day_end)
            .fetch_one(&mut *conn)
            .await
        }
        Some(tid) => {
            sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount), 0)::numeric
                 FROM ledger_entries
                 WHERE tenant_id = $3
                   AND entry_type = 'CHARGE'
                   AND created_at >= $1
                   AND created_at < $2",
            )
            .bind(day_start)
            .bind(day_end)
            .bind(tid)
            .fetch_one(&mut *conn)
            .await
        }
    }
}

/// Account-level sum of completed `transactions.amount` (`transaction_type = 'charge'`) in `[day_start, day_end)`.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_transactions_charge_amount_on_conn(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
) -> Result<Decimal, sqlx::Error> {
    match tenant_id {
        None => {
            sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount), 0)::numeric
                 FROM transactions
                 WHERE transaction_type = 'charge'
                   AND status = 'completed'
                   AND created_at >= $1
                   AND created_at < $2",
            )
            .bind(day_start)
            .bind(day_end)
            .fetch_one(&mut *conn)
            .await
        }
        Some(tid) => {
            sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount), 0)::numeric
                 FROM transactions
                 WHERE tenant_id = $3
                   AND transaction_type = 'charge'
                   AND status = 'completed'
                   AND created_at >= $1
                   AND created_at < $2",
            )
            .bind(day_start)
            .bind(day_end)
            .bind(tid)
            .fetch_one(&mut *conn)
            .await
        }
    }
}

/// Direct partition-pruned sum of `usage_records.billable_amount` (`charge_status = 'charged'`)
/// for a single `product_id` in `[day_start, day_end)`.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_raw_usage_billable_amount_by_product_on_conn(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    product_id: &str,
) -> Result<Decimal, UsageQueryError> {
    sum_raw_usage_billable_amount_by_product_on_conn_with_retention(
        conn,
        day_start,
        day_end,
        product_id,
        DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
    )
    .await
}

/// Direct partition-pruned sum of `usage_records.billable_amount` with explicit retention guard.
///
/// # Errors
///
/// 数据库失败或起点早于 `usage_records` 保留期下界时返回错误。
pub async fn sum_raw_usage_billable_amount_by_product_on_conn_with_retention(
    conn: &mut sqlx::PgConnection,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    product_id: &str,
    retention_days: i32,
) -> Result<Decimal, UsageQueryError> {
    ensure_usage_records_in_retention(day_start, Utc::now(), retention_days, "按产品直扫计费明细")
        .map_err(UsageQueryError::RetentionExceeded)?;
    let sum: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(billable_amount), 0)::numeric
         FROM usage_records
         WHERE recorded_at >= $1
           AND recorded_at < $2
           AND charge_status = 'charged'
           AND billable_amount > 0
           AND product_id = $3",
    )
    .bind(day_start)
    .bind(day_end)
    .bind(product_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(sum)
}

/// Scoped sum of `bill_items.total` for active customer bills matching the exact complete billing
/// period `[period_start, period_end)` (never compares single-day usage against a whole monthly bill).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn sum_bill_items_total_for_exact_period_on_conn(
    conn: &mut sqlx::PgConnection,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<&str>,
) -> Result<Option<Decimal>, sqlx::Error> {
    let has_exact_bill: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM bills b
             WHERE b.bill_kind = 'customer'
               AND b.status <> 'cancelled'
               AND b.billing_period_start = $1
               AND b.billing_period_end = $2
               AND ($3::uuid IS NULL OR b.tenant_id = $3)
         )",
    )
    .bind(period_start)
    .bind(period_end)
    .bind(tenant_id)
    .fetch_one(&mut *conn)
    .await?;
    if !has_exact_bill {
        return Ok(None);
    }
    let total: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(bi.total), 0)::numeric
         FROM bill_items bi
         INNER JOIN bills b ON b.id = bi.bill_id
         WHERE b.bill_kind = 'customer'
           AND b.status <> 'cancelled'
           AND b.billing_period_start = $1
           AND b.billing_period_end = $2
           AND ($3::uuid IS NULL OR b.tenant_id = $3)
           AND ($4::text IS NULL OR bi.metadata->>'product_id' = $4)",
    )
    .bind(period_start)
    .bind(period_end)
    .bind(tenant_id)
    .bind(product_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(total))
}

/// Open (flagged/acknowledged) discrepancies overlapping [from, to] dates.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_open_discrepancies_in_range(
    pool: &PgPool,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM reconciliation_discrepancies
         WHERE reconciliation_date >= $1
           AND reconciliation_date <= $2
           AND status IN ('flagged', 'acknowledged')",
    )
    .bind(from)
    .bind(to)
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ReconciliationDiscrepancyRow {
    pub id: uuid::Uuid,
    pub reconciliation_date: chrono::NaiveDate,
    pub scope_type: String,
    pub scope_id: String,
    pub billable_call_count: i64,
    pub upstream_preagg_call_count: i64,
    pub gateway_call_count: i64,
    pub discrepancy_ratio: Decimal,
    pub status: String,
    pub details: Option<serde_json::Value>,
    pub resolution_note: Option<String>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<uuid::Uuid>,
    pub created_at: DateTime<Utc>,
}

pub struct InsertReconciliationDiscrepancyParams<'a> {
    pub reconciliation_date: chrono::NaiveDate,
    pub scope_type: &'a str,
    pub scope_id: &'a str,
    pub billable_call_count: i64,
    pub upstream_preagg_call_count: i64,
    pub gateway_call_count: i64,
    pub discrepancy_ratio: Decimal,
    pub status: &'a str,
    pub details: Option<serde_json::Value>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn insert_reconciliation_discrepancy(
    pool: &PgPool,
    params: InsertReconciliationDiscrepancyParams<'_>,
) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO reconciliation_discrepancies (
            reconciliation_date, scope_type, scope_id,
            billable_call_count, upstream_preagg_call_count, gateway_call_count,
            discrepancy_ratio, status, details
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        RETURNING id",
    )
    .bind(params.reconciliation_date)
    .bind(params.scope_type)
    .bind(params.scope_id)
    .bind(params.billable_call_count)
    .bind(params.upstream_preagg_call_count)
    .bind(params.gateway_call_count)
    .bind(params.discrepancy_ratio)
    .bind(params.status)
    .bind(params.details)
    .fetch_one(pool)
    .await
}

pub struct ListReconciliationDiscrepanciesParams<'a> {
    pub from: Option<chrono::NaiveDate>,
    pub to: Option<chrono::NaiveDate>,
    pub status: Option<&'a str>,
    pub scope_type: Option<&'a str>,
    pub scope_id: Option<&'a str>,
    /// Free-text: id / date / status / scope / note (ILIKE).
    pub search: Option<&'a str>,
    pub filters: &'a [crate::list_query::ValidatedFilter],
    pub limit: i64,
    pub offset: i64,
}

fn push_recon_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    params: &ListReconciliationDiscrepanciesParams<'_>,
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(from) = params.from {
        builder.push(" AND reconciliation_date >= ");
        builder.push_bind(from);
    }
    if let Some(to) = params.to {
        builder.push(" AND reconciliation_date <= ");
        builder.push_bind(to);
    }
    if let Some(status) = params.status {
        builder.push(" AND status = ");
        builder.push_bind(status.to_string());
    }
    if let Some(scope_type) = params.scope_type {
        builder.push(" AND scope_type = ");
        builder.push_bind(scope_type.to_string());
    }
    if let Some(scope_id) = params.scope_id {
        builder.push(" AND scope_id = ");
        builder.push_bind(scope_id.to_string());
    }
    if let Some(search) = params.search {
        let pat = mazbri_core::config::contains_ilike_pattern(search);
        builder.push(" AND (id::text ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR reconciliation_date::text ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR status ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR scope_type ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR COALESCE(scope_id, '') ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR COALESCE(resolution_note, '') ILIKE ");
        builder.push_bind(pat);
        builder.push(" ESCAPE '\\')");
    }
    crate::list_query::apply_pg_filters(builder, params.filters)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_reconciliation_discrepancies(
    pool: &PgPool,
    params: &ListReconciliationDiscrepanciesParams<'_>,
) -> Result<i64, sqlx::Error> {
    let mut builder: QueryBuilder<_> =
        QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM reconciliation_discrepancies WHERE 1=1");
    push_recon_scope(&mut builder, params).map_err(|e| sqlx::Error::Protocol(e.message))?;
    Ok(builder.build().fetch_one(pool).await?.get(0))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_reconciliation_discrepancies(
    pool: &PgPool,
    params: ListReconciliationDiscrepanciesParams<'_>,
) -> Result<Vec<ReconciliationDiscrepancyRow>, sqlx::Error> {
    let mut builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT id, reconciliation_date, scope_type, scope_id, \
                billable_call_count, upstream_preagg_call_count, gateway_call_count, \
                discrepancy_ratio, status, details, \
                resolution_note, resolved_at, resolved_by, created_at \
         FROM reconciliation_discrepancies WHERE 1=1",
    );
    push_recon_scope(&mut builder, &params).map_err(|e| sqlx::Error::Protocol(e.message))?;
    builder.push(" ORDER BY reconciliation_date DESC, created_at DESC LIMIT ");
    builder.push_bind(params.limit);
    builder.push(" OFFSET ");
    builder.push_bind(params.offset);
    builder.build_query_as().fetch_all(pool).await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_reconciliation_discrepancy(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<ReconciliationDiscrepancyRow>, sqlx::Error> {
    sqlx::query_as::<_, ReconciliationDiscrepancyRow>(
        "SELECT id, reconciliation_date, scope_type, scope_id,
                billable_call_count, upstream_preagg_call_count, gateway_call_count,
                discrepancy_ratio, status, details,
                resolution_note, resolved_at, resolved_by, created_at
         FROM reconciliation_discrepancies
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub struct UpdateReconciliationDiscrepancyParams<'a> {
    pub id: uuid::Uuid,
    pub status: &'a str,
    pub resolution_note: Option<&'a str>,
    pub resolved_by: Option<uuid::Uuid>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_reconciliation_discrepancy(
    pool: &PgPool,
    params: UpdateReconciliationDiscrepancyParams<'_>,
) -> Result<Option<ReconciliationDiscrepancyRow>, sqlx::Error> {
    sqlx::query_as::<_, ReconciliationDiscrepancyRow>(
        "UPDATE reconciliation_discrepancies
         SET status = $2,
             resolution_note = COALESCE($3, resolution_note),
             resolved_at = NOW(),
             resolved_by = $4
         WHERE id = $1
         RETURNING id, reconciliation_date, scope_type, scope_id,
                   billable_call_count, upstream_preagg_call_count, gateway_call_count,
                   discrepancy_ratio, status, details,
                   resolution_note, resolved_at, resolved_by, created_at",
    )
    .bind(params.id)
    .bind(params.status)
    .bind(params.resolution_note)
    .bind(params.resolved_by)
    .fetch_optional(pool)
    .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_reconciliation_discrepancy(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<uuid::Uuid>, sqlx::Error> {
    sqlx::query_scalar::<_, uuid::Uuid>(
        "DELETE FROM reconciliation_discrepancies WHERE id = $1 RETURNING id",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}
