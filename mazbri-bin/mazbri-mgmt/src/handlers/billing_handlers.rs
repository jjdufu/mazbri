use super::AppState;
use crate::audit::{AuditAction, AuditResourceType, create_audit_log, extract_client_ip};
use crate::handlers::mfa_guard::require_category;
use crate::middleware::auth::{AdminClaims, is_business_admin};
use crate::middleware::role_projection::mask_webhook_url;
use crate::response::ApiResponse;
use crate::services::billing as svc;
use crate::services::mfa::Category;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Query, State},
    http::HeaderMap,
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::str::FromStr;
use tracing::debug;
use uuid::Uuid;
const fn default_limit() -> u32 {
    20
}
const fn default_page() -> u32 {
    1
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillListQuery {
    pub tenant_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub q: Option<String>,
    pub status: Option<String>,
    /// JSON array of `{field,op,value}` list filters.
    #[serde(default)]
    pub filters: Option<String>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_limit")]
    pub page_size: u32,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountListQuery {
    pub tenant_id: Option<uuid::Uuid>,
    pub status: Option<String>,
    pub cursor: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: u32,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdjustmentRequest {
    pub tenant_id: Uuid,
    pub amount: Decimal,
    pub direction: String,
    pub description: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateBillRequest {
    #[serde(default)]
    pub bill_kind: String,
    #[serde(default)]
    pub tenant_code: Option<String>,
    #[serde(default)]
    pub upstream_scope_type: Option<String>,
    #[serde(default)]
    pub upstream_scope_id: Option<String>,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    #[serde(default)]
    pub force_ignore_discrepancies: bool,
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bills(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Query(query): Query<BillListQuery>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can list bills",
        )
        .into_response());
    }
    debug!("Listing bills (by {})", claims.sub);
    let retention_days = state.billing_retention.get().await;
    let result = svc::list_bills(
        &state.db,
        svc::ListBillsParams {
            billing_db: &state.billing_db,
            tenant_id: query.tenant_id,
            search: query.q,
            status: query.status,
            filters_json: query.filters,
            page: query.page,
            page_size: query.page_size,
            usage_records_retention_days: retention_days,
        },
    )
    .await?;
    Ok(ApiResponse::ok(result).into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_bill(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can view bills",
        )
        .into_response());
    }
    debug!("Fetching bill {} (by {})", id, claims.sub);
    let retention_days = state.billing_retention.get().await;
    let result = svc::get_bill(&state.db, &state.billing_db, id, retention_days).await?;
    Ok(ApiResponse::ok(result).into_response())
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillStatusUpdateRequest {
    pub status: String,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_bill_status(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(payload): Json<BillStatusUpdateRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can update bill status",
        )
        .into_response());
    }
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid operator ID format",
        )
        .into_response());
    };
    let client_ip = extract_client_ip(&headers, Some(addr));
    let status = payload.status.clone();
    let retention_days = state.billing_retention.get().await;
    let result = svc::update_bill_status(
        &state.db,
        &state.billing_db,
        id,
        &payload.status,
        retention_days,
    )
    .await?;
    state.audit.log(create_audit_log(
        operator_id,
        AuditAction::BillStatusUpdate,
        AuditResourceType::Account,
        id.to_string(),
        Some(serde_json::json!({ "bill_id": id, "status": status })),
        client_ip,
    ));
    Ok(ApiResponse::ok(result).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_bill(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, svc::BillingError> {
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can delete bills",
        )
        .into_response());
    }
    let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid operator ID format",
        )
        .into_response());
    };
    let client_ip = extract_client_ip(&headers, Some(addr));
    debug!("Deleting bill {} (by {})", id, claims.sub);
    let deleted_id = svc::delete_bill(&state.billing_db, id).await?;
    state.audit.log(create_audit_log(
        operator_id,
        AuditAction::BillDelete,
        AuditResourceType::Account,
        deleted_id.to_string(),
        Some(serde_json::json!({ "bill_id" : deleted_id })),
        client_ip,
    ));
    Ok(ApiResponse::ok(serde_json::json!(
        { "bill_id" : deleted_id, "message" : "Bill deleted successfully" }
    ))
    .into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_accounts(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Query(query): Query<AccountListQuery>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can list billing accounts",
        )
        .into_response());
    }
    debug!("Listing accounts (by {})", claims.sub);
    let result = svc::list_accounts(
        &state.billing_db,
        query.tenant_id,
        query.status,
        query.cursor,
        query.limit,
    )
    .await?;
    Ok(ApiResponse::ok(result).into_response())
}
fn bad_request(message: &str) -> axum::response::Response {
    ApiResponse::err(axum::http::StatusCode::BAD_REQUEST, message).into_response()
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// 生成结果：`Ok((bill_id, audit_details))` 或直接返回的拒绝响应。
type GeneratedBill = Result<(Uuid, serde_json::Value), axum::response::Response>;

async fn generate_customer_bill(
    state: &AppState,
    payload: &GenerateBillRequest,
) -> Result<GeneratedBill, svc::BillingError> {
    let (period_start, period_end) = (payload.period_start, payload.period_end);
    let Some(tenant_code) = non_empty(payload.tenant_code.as_deref()) else {
        return Ok(Err(bad_request("Customer bill requires tenant_code")));
    };
    let tenant_id = match crate::services::tenant::resolve_tenant_id(&state.db, tenant_code).await {
        Ok(id) => id,
        Err(error) => return Ok(Err(error.into_response())),
    };
    let retention_days = state.billing_retention.get().await;
    let bill_id =
        svc::generate_bill(&state.billing_service, tenant_id, period_start, period_end).await?;
    svc::snapshot_customer_bill_items_with_retention(
        &state.billing_db,
        bill_id,
        tenant_id,
        period_start,
        period_end,
        retention_days,
    )
    .await?;
    Ok(Ok((
        bill_id,
        serde_json::json!({
            "bill_kind": "customer",
            "tenant_code": tenant_code,
            "tenant_id": tenant_id,
            "period_start": period_start.to_rfc3339(),
            "period_end": period_end.to_rfc3339(),
        }),
    )))
}

/// 解析上游账单范围：`(scope_type, scope_id, scope)`，失败返回提示文案。
fn parse_upstream_scope(
    payload: &GenerateBillRequest,
) -> Result<(String, Uuid, svc::UpstreamBillScope), &'static str> {
    let scope_type = non_empty(payload.upstream_scope_type.as_deref())
        .ok_or("Upstream bill requires upstream_scope_type")?
        .to_lowercase();
    let scope_id = non_empty(payload.upstream_scope_id.as_deref())
        .ok_or("Upstream bill requires upstream_scope_id")?;
    let scope_id =
        Uuid::parse_str(scope_id).map_err(|_| "upstream_scope_id must be a valid UUID")?;
    let scope = match scope_type.as_str() {
        "channel" => svc::UpstreamBillScope::channel(scope_id),
        "supplier" => svc::UpstreamBillScope::supplier(scope_id),
        _ => return Err("upstream_scope_type must be channel or supplier"),
    };
    Ok((scope_type, scope_id, scope))
}

async fn generate_upstream_bill(
    state: &AppState,
    payload: &GenerateBillRequest,
) -> Result<GeneratedBill, svc::BillingError> {
    let (period_start, period_end) = (payload.period_start, payload.period_end);
    let (scope_type, scope_id, scope) = match parse_upstream_scope(payload) {
        Ok(parsed) => parsed,
        Err(message) => return Ok(Err(bad_request(message))),
    };
    let retention_days = state.billing_retention.get().await;
    let bill_id = svc::generate_upstream_bill(
        &state.billing_db,
        &state.db,
        &state.analytics_client,
        period_start,
        period_end,
        Some(scope),
        retention_days,
    )
    .await?;
    Ok(Ok((
        bill_id,
        serde_json::json!({
            "bill_kind": "upstream",
            "upstream_scope_type": scope_type,
            "upstream_scope_id": scope_id,
            "period_start": period_start.to_rfc3339(),
            "period_end": period_end.to_rfc3339(),
        }),
    )))
}

async fn check_open_discrepancies_gate(
    state: &AppState,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    force_ignore_discrepancies: bool,
) -> Result<Option<axum::response::Response>, svc::BillingError> {
    if force_ignore_discrepancies {
        return Ok(None);
    }
    let recon_runtime = state.billing_reconciliation_settings.get().await;
    if !recon_runtime.warn_on_open_discrepancies_before_bill {
        return Ok(None);
    }
    let Some(summary) =
        svc::open_discrepancy_summary_for_period(&state.billing_db, period_start, period_end)
            .await?
    else {
        return Ok(None);
    };
    let response = (
        axum::http::StatusCode::CONFLICT,
        axum::Json(serde_json::json!({
            "error": format!(
                "账期 {} 至 {} 存在 {} 条未解决对账差异，请确认后继续出账",
                summary.from, summary.to, summary.count
            ),
            "code": "OPEN_DISCREPANCIES_CONFIRM_REQUIRED",
            "discrepancy_count": summary.count,
            "period_from": summary.from.to_string(),
            "period_to": summary.to.to_string(),
        })),
    )
        .into_response();
    Ok(Some(response))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn generate_bill(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Json(payload): Json<GenerateBillRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can generate bills",
        )
        .into_response());
    }
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid operator ID format",
        )
        .into_response());
    };
    let client_ip = extract_client_ip(&headers, Some(addr));
    let bill_kind = payload.bill_kind.trim().to_lowercase();
    let period_start = payload.period_start;
    let period_end = payload.period_end;
    if period_end <= period_start {
        return Ok(bad_request("period_end must be after period_start"));
    }
    let is_customer = bill_kind.is_empty() || bill_kind == "customer";
    let is_upstream = bill_kind == "upstream";
    if !is_customer && !is_upstream {
        return Ok(bad_request("bill_kind must be customer or upstream"));
    }
    if is_customer && non_empty(payload.tenant_code.as_deref()).is_none() {
        return Ok(bad_request("Customer bill requires tenant_code"));
    }
    if is_upstream && let Err(message) = parse_upstream_scope(&payload) {
        return Ok(bad_request(message));
    }
    if let Some(gate_response) = check_open_discrepancies_gate(
        &state,
        period_start,
        period_end,
        payload.force_ignore_discrepancies,
    )
    .await?
    {
        return Ok(gate_response);
    }
    let generated = if is_customer {
        generate_customer_bill(&state, &payload).await?
    } else {
        generate_upstream_bill(&state, &payload).await?
    };
    let (bill_id, audit_details) = match generated {
        Ok(generated) => generated,
        Err(response) => return Ok(response),
    };
    let mut warnings: Vec<String> = Vec::new();
    let recon_runtime = state.billing_reconciliation_settings.get().await;
    if recon_runtime.warn_on_open_discrepancies_before_bill
        && let Ok(Some(msg)) =
            svc::open_discrepancy_warning_for_period(&state.billing_db, period_start, period_end)
                .await
    {
        warnings.push(msg);
    }

    state.audit.log(create_audit_log(
        operator_id,
        AuditAction::BillGenerate,
        AuditResourceType::Account,
        bill_id.to_string(),
        Some(audit_details),
        client_ip,
    ));
    Ok(ApiResponse::ok(serde_json::json!({
        "bill_id": bill_id,
        "message": "Bill generated successfully",
        "warnings": warnings,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconciliationAuditRequest {
    pub reconciliation_date: chrono::NaiveDate,
    #[serde(default)]
    pub scope_type: Option<String>,
    #[serde(default)]
    pub scope_id: Option<String>,
}

fn loss_ratio_threshold_decimal(threshold: f64) -> Decimal {
    // conf stores f64; convert via string for stable Decimal scale.
    Decimal::from_str(&format!("{threshold:.8}")).unwrap_or_else(|_| Decimal::new(5, 2))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn run_reconciliation_audit(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Json(payload): Json<ReconciliationAuditRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can run reconciliation audit",
        )
        .into_response());
    }

    let recon_cfg = state.billing_reconciliation_settings.get().await;
    let scope_type = payload
        .scope_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(recon_cfg.default_scope_type.as_str())
        .to_string();
    let scope_id = payload
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(recon_cfg.default_scope_id.as_str())
        .to_string();
    let threshold = loss_ratio_threshold_decimal(recon_cfg.loss_ratio_threshold);
    let retention_days = state.billing_retention.get().await;
    let options = svc::ReconciliationAuditOptions {
        loss_ratio_threshold: threshold,
        include_amount_recon: recon_cfg.sources.include_amount_recon,
        usage_records_retention_days: retention_days,
    };

    let result = svc::execute_reconciliation_audit(
        &state.billing_db,
        &state.analytics_client,
        payload.reconciliation_date,
        &scope_type,
        &scope_id,
        options,
    )
    .await?;

    if let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) {
        let client_ip = extract_client_ip(&headers, Some(addr));
        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::ReconciliationAudit,
            AuditResourceType::Account,
            result.discrepancy_id.to_string(),
            Some(serde_json::json!({
                "reconciliation_date": result.reconciliation_date.to_string(),
                "scope_type": result.scope_type,
                "scope_id": result.scope_id,
                "billable_call_count": result.billable_call_count,
                "upstream_preagg_call_count": result.upstream_preagg_call_count,
                "gateway_call_count": result.gateway_call_count,
                "error": result.error,
                "loss_ratio": result.loss_ratio.to_string(),
                "loss_ratio_threshold": result.loss_ratio_threshold.to_string(),
                "status": result.status,
            })),
            client_ip,
        ));
    }

    Ok(ApiResponse::ok(result).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconciliationDiscrepancyListQuery {
    pub from: Option<chrono::NaiveDate>,
    pub to: Option<chrono::NaiveDate>,
    pub status: Option<String>,
    pub scope_type: Option<String>,
    pub scope_id: Option<String>,
    /// Free-text keyword (id / date / status / scope / note).
    #[serde(default)]
    pub q: Option<String>,
    /// JSON array of `{field,op,value}` list filters.
    #[serde(default)]
    pub filters: Option<String>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_limit")]
    pub page_size: u32,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_reconciliation_discrepancies(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Query(query): Query<ReconciliationDiscrepancyListQuery>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can list reconciliation discrepancies",
        )
        .into_response());
    }

    let result = svc::list_reconciliation_discrepancies(
        &state.billing_db,
        svc::ListDiscrepanciesParams {
            from: query.from,
            to: query.to,
            status: query.status,
            scope_type: query.scope_type,
            scope_id: query.scope_id,
            search: query.q,
            filters_json: query.filters,
            page: query.page,
            page_size: query.page_size,
        },
    )
    .await?;
    Ok(ApiResponse::ok(result).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateReconciliationDiscrepancyRequest {
    pub status: String,
    #[serde(default)]
    pub resolution_note: Option<String>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_reconciliation_discrepancy(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(payload): Json<UpdateReconciliationDiscrepancyRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can update reconciliation discrepancies",
        )
        .into_response());
    }

    let operator_id = uuid::Uuid::parse_str(&claims.user_id).ok();

    let result = svc::update_reconciliation_discrepancy(
        &state.billing_db,
        id,
        &payload.status,
        payload.resolution_note.as_deref(),
        operator_id,
    )
    .await?;

    if let Some(operator_id) = operator_id {
        let client_ip = extract_client_ip(&headers, Some(addr));
        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::ReconciliationDiscrepancyUpdate,
            AuditResourceType::Account,
            result.id.to_string(),
            Some(serde_json::json!({
                "status": result.status,
                "resolution_note": result.resolution_note,
                "reconciliation_date": result.reconciliation_date.to_string(),
            })),
            client_ip,
        ));
    }

    Ok(ApiResponse::ok(result).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_reconciliation_discrepancy(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, svc::BillingError> {
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can delete reconciliation discrepancies",
        )
        .into_response());
    }
    let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid operator ID format",
        )
        .into_response());
    };
    let client_ip = extract_client_ip(&headers, Some(addr));
    debug!(
        "Deleting reconciliation discrepancy {} (by {})",
        id, claims.sub
    );
    let deleted_id = svc::delete_reconciliation_discrepancy(&state.billing_db, id).await?;
    state.audit.log(create_audit_log(
        operator_id,
        AuditAction::ReconciliationDiscrepancyDelete,
        AuditResourceType::Account,
        deleted_id.to_string(),
        Some(serde_json::json!({ "discrepancy_id": deleted_id })),
        client_ip,
    ));
    Ok(ApiResponse::ok(serde_json::json!({
        "id": deleted_id,
        "message": "Reconciliation discrepancy deleted successfully"
    }))
    .into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_reconciliation_settings(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can view reconciliation settings",
        )
        .into_response());
    }
    let mut settings = state.billing_reconciliation_settings.get().await;
    settings.alert.webhook_url = mask_webhook_url(&settings.alert.webhook_url);
    Ok(ApiResponse::ok(settings).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_reconciliation_settings(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Json(payload): Json<crate::services::BillingReconciliationRuntimeSettings>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can update reconciliation settings",
        )
        .into_response());
    }
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }

    let mut settings = state
        .billing_reconciliation_settings
        .save(payload, &state.ssrf_checker)
        .await
        .map_err(svc::BillingError::Validation)?;
    settings.alert.webhook_url = mask_webhook_url(&settings.alert.webhook_url);

    if let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) {
        let client_ip = extract_client_ip(&headers, Some(addr));
        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::ReconciliationSettingsUpdate,
            AuditResourceType::System,
            "billing_reconciliation".to_string(),
            Some(serde_json::to_value(&settings).unwrap_or_else(|_| serde_json::json!({}))),
            client_ip,
        ));
    }

    Ok(ApiResponse::ok(settings).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBillAdjustmentRequest {
    pub adjustment_type: String,
    pub amount: Decimal,
    pub reason: String,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_bill_adjustment(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(payload): Json<CreateBillAdjustmentRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can create bill adjustments",
        )
        .into_response());
    }
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    let operator_id = uuid::Uuid::parse_str(&claims.user_id).ok();
    let result = svc::create_bill_adjustment(
        &state.billing_db,
        id,
        &payload.adjustment_type,
        payload.amount,
        &payload.reason,
        operator_id,
    )
    .await?;

    if let Some(operator_id) = operator_id {
        let client_ip = extract_client_ip(&headers, Some(addr));
        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::BillAdjustmentCreate,
            AuditResourceType::Account,
            result.id.to_string(),
            Some(serde_json::json!({
                "bill_id": result.bill_id,
                "adjustment_type": result.adjustment_type,
                "amount": result.amount.to_string(),
                "reason": result.reason,
                "status": result.status,
                "ledger_only": true,
            })),
            client_ip,
        ));
    }

    Ok(ApiResponse::ok(result).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bill_adjustments(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can list bill adjustments",
        )
        .into_response());
    }
    let items = svc::list_bill_adjustments_for_bill(&state.billing_db, id).await?;
    Ok(ApiResponse::ok(serde_json::json!({ "items": items })).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalBillAdjustmentListQuery {
    pub bill_id: Option<uuid::Uuid>,
    pub tenant_id: Option<uuid::Uuid>,
    pub status: Option<String>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_limit")]
    pub page_size: u32,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_global_bill_adjustments(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Query(query): Query<GlobalBillAdjustmentListQuery>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can list bill adjustments",
        )
        .into_response());
    }
    let result = svc::list_billing_adjustments(
        &state.billing_db,
        query.bill_id,
        query.tenant_id,
        query.status,
        query.page,
        query.page_size,
    )
    .await?;
    Ok(ApiResponse::ok(result).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn void_bill_adjustment(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can void bill adjustments",
        )
        .into_response());
    }
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }
    let result = svc::void_bill_adjustment(&state.billing_db, id).await?;
    if let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) {
        let client_ip = extract_client_ip(&headers, Some(addr));
        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::BillAdjustmentVoid,
            AuditResourceType::Account,
            result.id.to_string(),
            Some(serde_json::json!({
                "bill_id": result.bill_id,
                "status": result.status,
            })),
            client_ip,
        ));
    }
    Ok(ApiResponse::ok(result).into_response())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn generate_bill_async(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Json(payload): Json<GenerateBillRequest>,
) -> Result<axum::response::Response, svc::BillingError> {
    if !is_business_admin(&claims) {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::FORBIDDEN,
            "Only super administrators or administrators can generate bills",
        )
        .into_response());
    }
    // 与同步生成账单（generate_bill）一致：异步入口同样要求 MFA，避免绕过。
    if let Err(response) = require_category(&state, &claims, Category::Finance).await {
        return Ok(*response);
    }

    let Ok(operator_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return Ok(ApiResponse::err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid operator ID format",
        )
        .into_response());
    };
    let client_ip = extract_client_ip(&headers, Some(addr));
    let bill_kind = payload.bill_kind.trim().to_lowercase();
    let period_start = payload.period_start;
    let period_end = payload.period_end;

    if bill_kind == "supplier" || bill_kind == "upstream" {
        let scope_type = payload
            .upstream_scope_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("supplier")
            .to_lowercase();
        let scope_id = match payload
            .upstream_scope_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(raw) => Some(Uuid::parse_str(raw).map_err(|_| {
                svc::BillingError::Validation("upstream_scope_id must be a valid UUID".to_string())
            })?),
            None => None,
        };

        let scope = match scope_id {
            Some(id) => match scope_type.as_str() {
                "channel" => Some(svc::UpstreamBillScope::channel(id)),
                "supplier" => Some(svc::UpstreamBillScope::supplier(id)),
                _ => {
                    return Err(svc::BillingError::Validation(
                        "upstream_scope_type must be channel or supplier".to_string(),
                    ));
                }
            },
            None => None,
        };

        if period_end <= period_start {
            return Ok(bad_request("period_end must be after period_start"));
        }
        if let Some(gate_response) = check_open_discrepancies_gate(
            &state,
            period_start,
            period_end,
            payload.force_ignore_discrepancies,
        )
        .await?
        {
            return Ok(gate_response);
        }

        let retention_days = state.billing_retention.get().await;
        let summary = svc::execute_upstream_billing_job(
            &state.billing_db,
            &state.db,
            &state.analytics_client,
            period_start,
            period_end,
            scope,
            retention_days,
        )
        .await?;

        state.audit.log(create_audit_log(
            operator_id,
            AuditAction::BillGenerate,
            AuditResourceType::Account,
            summary.bill_id.to_string(),
            Some(serde_json::json!({
                "bill_kind": "upstream",
                "summary": summary,
            })),
            client_ip,
        ));

        Ok(ApiResponse::ok(summary).into_response())
    } else {
        generate_bill(
            State(state),
            ConnectInfo(addr),
            Extension(claims),
            headers,
            Json(payload),
        )
        .await
    }
}
