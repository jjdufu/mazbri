use super::{BillingError, DateTime, Decimal, Serialize, Utc, error, repo};

/// Atomically generates (or updates active non-cancelled) customer bill header AND snapshots
/// `bill_items` in a single PostgreSQL transaction from `usage_hourly_rollup ∪ usage_rollup_delta`
/// over the UTC hour-aligned half-open window `[period_start, period_end)`.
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
