use super::{
    BillDetailResponse, BillListPagination, BillListResponse, BillListSummary, BillStatus,
    BillingError, FromStr, PgPool, Utc, enrich_bill_rows, error, normalize_bill_status, repo,
    tenant_repo, validate_limit,
};
use chrono::{Datelike, FixedOffset, NaiveDate, TimeZone};
use moka::future::Cache;
use rust_decimal::Decimal;
use std::sync::LazyLock;
use std::time::Duration;

static UNBILLED_USAGE_CACHE: LazyLock<Cache<i32, Decimal>> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(4)
        .time_to_live(Duration::from_secs(30))
        .build()
});

/// 近 2 个自然月（含当前月与上一完整自然月）东八区零点下界，用于裁剪 `usage_records` 分区扫描。
fn recent_two_calendar_months_start_utc(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    let tz = FixedOffset::east_opt(8 * 3600).expect("+08:00 offset");
    let local = now.with_timezone(&tz).date_naive();
    let (year, month) = if local.month() == 1 {
        (local.year() - 1, 12)
    } else {
        (local.year(), local.month() - 1)
    };
    let start_day = NaiveDate::from_ymd_opt(year, month, 1).expect("valid first of month");
    tz.from_local_datetime(&start_day.and_hms_opt(0, 0, 0).expect("midnight"))
        .single()
        .expect("unique +08 midnight")
        .with_timezone(&Utc)
}

/// `list_bills` 的入参。
pub struct ListBillsParams<'a> {
    pub billing_db: &'a PgPool,
    pub tenant_id: Option<uuid::Uuid>,
    pub search: Option<String>,
    pub status: Option<String>,
    pub filters_json: Option<String>,
    pub page: u32,
    pub page_size: u32,
    pub usage_records_retention_days: i32,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bills(
    db: &PgPool,
    params: ListBillsParams<'_>,
) -> Result<BillListResponse, BillingError> {
    let ListBillsParams {
        billing_db,
        tenant_id,
        search,
        status,
        filters_json,
        page,
        page_size,
        usage_records_retention_days,
    } = params;
    validate_limit(page_size)?;
    let page = page.max(1);
    let status = normalize_bill_status(status.as_ref())?;
    let search = search
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let search_pattern = search
        .as_deref()
        .map(mazbri_core::config::contains_ilike_pattern);
    let search_ref = search_pattern.as_deref();
    let filters = crate::list_query::parse_and_validate_filters(
        filters_json.as_deref(),
        &crate::list_query::bills_catalog(),
    )
    .map_err(|e| BillingError::Validation(e.message))?;
    // Customer bills store empty party_*; UI shows platform tenant name/code.
    // Resolve those identities on the platform DB, then filter billing rows by tenant_id.
    let matched_tenant_ids = if let Some(ref needle) = search {
        tenant_repo::search_tenant_ids(db, needle)
            .await
            .map_err(|e| {
                error!("Database error resolving tenants for bill search: {}", e);
                BillingError::Database
            })?
    } else {
        Vec::new()
    };
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let total = repo::count_bills(
        billing_db,
        tenant_id,
        search_ref,
        &matched_tenant_ids,
        status.as_deref(),
        &filters,
    )
    .await
    .map_err(|e| {
        error!("Database error counting bills: {}", e);
        BillingError::Database
    })?;
    let bills = repo::list_bills(
        billing_db,
        repo::ListBillsQuery {
            tenant_id,
            search: search_ref,
            matched_tenant_ids: &matched_tenant_ids,
            status: status.as_deref(),
            filters: &filters,
            limit: i64::from(page_size),
            offset,
        },
    )
    .await
    .map_err(|e| {
        error!("Database error listing bills: {}", e);
        BillingError::Database
    })?;
    let bills = enrich_bill_rows(db, bills).await?;
    let total_pages = mazbri_core::num::f64_to_u64(
        (mazbri_core::num::i64_to_f64(total) / f64::from(page_size)).ceil(),
    );
    let has_active_filters =
        tenant_id.is_some() || search.is_some() || status.is_some() || !filters.is_empty();
    let summary = load_bill_list_summary(
        billing_db,
        total,
        has_active_filters,
        usage_records_retention_days,
    )
    .await?;
    Ok(BillListResponse {
        items: bills,
        pagination: BillListPagination {
            page,
            page_size,
            total,
            total_pages,
        },
        summary,
    })
}

/// 账单列表空态 hint：有结果 → `ok`；筛选无命中 → `filtered_empty`；
/// 无账单但有未出账用量 → `pending_generation`；否则 → `no_billing_cycle`。
#[must_use]
pub fn bill_list_status_hint(
    filtered_total: i64,
    has_active_filters: bool,
    unbilled: Decimal,
) -> &'static str {
    if filtered_total > 0 {
        "ok"
    } else if has_active_filters {
        "filtered_empty"
    } else if unbilled > Decimal::ZERO {
        "pending_generation"
    } else {
        "no_billing_cycle"
    }
}

/// 拉取未出账用量与最近出账时间，拼装列表 `summary`。
async fn load_bill_list_summary(
    billing_db: &PgPool,
    filtered_total: i64,
    has_active_filters: bool,
    usage_records_retention_days: i32,
) -> Result<BillListSummary, BillingError> {
    let since = recent_two_calendar_months_start_utc(Utc::now());
    let retention_days = usage_records_retention_days.max(1);
    let (last_generated_at, unbilled) = tokio::try_join!(
        async {
            repo::last_bill_generated_at(billing_db).await.map_err(|e| {
                error!("Database error fetching last bill generated_at: {}", e);
                BillingError::Database
            })
        },
        async {
            UNBILLED_USAGE_CACHE
                .try_get_with(retention_days, async {
                    repo::unbilled_usage_amount_with_retention(billing_db, since, retention_days)
                        .await
                })
                .await
                .map_err(|e| match e.as_ref() {
                    repo::UsageQueryError::RetentionExceeded(msg) => {
                        BillingError::Validation(msg.clone())
                    }
                    repo::UsageQueryError::Database(err) => {
                        error!("Database error summing unbilled usage: {}", err);
                        BillingError::Database
                    }
                })
        },
    )?;
    Ok(BillListSummary {
        unbilled_usage: unbilled.normalize().to_string(),
        last_generated_at,
        status_hint: bill_list_status_hint(filtered_total, has_active_filters, unbilled),
    })
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_bill(
    db: &PgPool,
    billing_db: &PgPool,
    bill_id: uuid::Uuid,
    usage_records_retention_days: i32,
) -> Result<BillDetailResponse, BillingError> {
    let bill = repo::get_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!("Database error fetching bill {}: {}", bill_id, e);
            BillingError::Database
        })?
        .ok_or(BillingError::BillNotFound(bill_id))?;
    let bill = enrich_bill_rows(db, vec![bill])
        .await?
        .into_iter()
        .next()
        .ok_or(BillingError::Database)?;
    let items =
        repo::list_bill_items_with_retention(billing_db, &bill, usage_records_retention_days)
            .await
            .map_err(|e| match e {
                repo::UsageQueryError::RetentionExceeded(msg) => BillingError::Validation(msg),
                repo::UsageQueryError::Database(err) => {
                    error!("Database error listing bill items {}: {}", bill_id, err);
                    BillingError::Database
                }
            })?;
    Ok(BillDetailResponse { bill, items })
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_bill(pool: &PgPool, bill_id: uuid::Uuid) -> Result<uuid::Uuid, BillingError> {
    if let Some(deleted_id) = repo::delete_bill(pool, bill_id).await.map_err(|e| {
        error!("Database error deleting bill {}: {}", bill_id, e);
        BillingError::Database
    })? {
        return Ok(deleted_id);
    }
    let existing = repo::get_bill(pool, bill_id).await.map_err(|e| {
        error!(
            "Database error checking bill {} after delete miss: {}",
            bill_id, e
        );
        BillingError::Database
    })?;
    match existing {
        Some(bill) => Err(BillingError::Conflict(format!(
            "Cannot delete bill {} in status '{}'; only pending or cancelled bills can be deleted",
            bill_id, bill.status
        ))),
        None => Err(BillingError::BillNotFound(bill_id)),
    }
}

/// Allowed transitions for operator status flow (H-17).
pub(super) fn can_transition_bill_status(from: BillStatus, to: BillStatus) -> bool {
    use BillStatus::{Cancelled, Overdue, Paid, Pending, Processing};
    matches!(
        (from, to),
        (Pending, Processing | Paid | Overdue | Cancelled)
            | (Processing | Overdue, Paid)
            | (Processing, Overdue | Cancelled)
            | (Overdue, Cancelled)
    )
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_bill_status(
    db: &PgPool,
    billing_db: &PgPool,
    bill_id: uuid::Uuid,
    new_status: &str,
    usage_records_retention_days: i32,
) -> Result<BillDetailResponse, BillingError> {
    let target = BillStatus::from_str(&new_status.to_lowercase()).map_err(|e| {
        BillingError::InvalidBillStatus(format!(
            "Invalid status '{new_status}': {e}. Valid: pending, processing, paid, overdue, cancelled"
        ))
    })?;
    let current = repo::get_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!("Database error fetching bill {}: {}", bill_id, e);
            BillingError::Database
        })?
        .ok_or(BillingError::BillNotFound(bill_id))?;
    let from = BillStatus::from_str(&current.status)
        .map_err(|e| BillingError::InvalidBillStatus(format!("Stored status invalid: {e}")))?;
    if from == target {
        return get_bill(db, billing_db, bill_id, usage_records_retention_days).await;
    }
    if !can_transition_bill_status(from, target) {
        return Err(BillingError::Validation(format!(
            "Cannot transition bill status from '{from}' to '{target}'"
        )));
    }
    let paid_at = if target == BillStatus::Paid {
        Some(Utc::now())
    } else {
        None
    };
    let updated = repo::update_bill_status(
        billing_db,
        bill_id,
        &target.to_string(),
        &current.status,
        paid_at,
    )
    .await
    .map_err(|e| {
        error!("Database error updating bill status {}: {}", bill_id, e);
        BillingError::Database
    })?;
    if !updated {
        return Err(BillingError::Conflict(format!(
            "Bill {bill_id} status changed concurrently; retry after refreshing"
        )));
    }
    get_bill(db, billing_db, bill_id, usage_records_retention_days).await
}

#[cfg(test)]
mod tests {
    use super::bill_list_status_hint;
    use rust_decimal::Decimal;

    #[test]
    fn status_hint_covers_lifecycle_cases() {
        assert_eq!(bill_list_status_hint(3, false, Decimal::ZERO), "ok");
        assert_eq!(
            bill_list_status_hint(0, true, Decimal::new(10, 0)),
            "filtered_empty"
        );
        assert_eq!(
            bill_list_status_hint(0, false, Decimal::new(10, 0)),
            "pending_generation"
        );
        assert_eq!(
            bill_list_status_hint(0, false, Decimal::ZERO),
            "no_billing_cycle"
        );
    }
}
