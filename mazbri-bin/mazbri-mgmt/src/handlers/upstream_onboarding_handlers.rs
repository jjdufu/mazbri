use crate::audit::extract_client_ip;
use crate::error::ApiError;
use crate::handlers::AppState;
use crate::middleware::auth::{AdminClaims, extract_user_id, is_admin, is_business_admin};
use crate::response::ApiResponse;
use crate::services::upstream_connector::guard_privileged_tls_mutation;
use crate::services::upstream_onboarding as svc;
use axum::response::Response;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, State},
    http::HeaderMap,
    response::IntoResponse,
};
use serde::Deserialize;

/// POST /api/v1/mgmt/upstreams/onboarding
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn onboard_upstream(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Json(payload): Json<svc::UpstreamOnboardingRequest>,
) -> Result<Response, ApiError> {
    if !is_business_admin(&claims) {
        return Err(ApiError::Forbidden);
    }
    if let Some(ref cfg) = payload.supplier.config {
        crate::services::upstream_connector::reject_client_enc_in_supplier_config(cfg)?;
        guard_privileged_tls_mutation(Some(cfg), None, is_admin(&claims))?;
        if crate::services::upstream_connector::supplier_config_has_secrets_to_seal(cfg) {
            crate::services::root_package::ensure_root_material_keyring_for_write_raw(
                &state.cert_http_client,
                &state.cert_service.url,
                &state.cert_service.token,
            )
            .await?;
        }
    }
    let data = svc::onboard(
        &state.db,
        state.connector_runtime.ssrf(),
        &state.audit,
        &payload,
        extract_user_id(&claims)?,
        &claims.sub,
        extract_client_ip(&headers, Some(addr)),
    )
    .await?;
    if data.dry_run {
        return Ok(ApiResponse::ok(data).into_response());
    }
    Ok(crate::response::created(data))
}

/// POST /api/v1/mgmt/upstreams/onboarding/dry-run
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn onboard_upstream_dry_run(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Json(payload): Json<svc::UpstreamOnboardingRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if !is_business_admin(&claims) {
        return Err(ApiError::Forbidden);
    }
    if let Some(ref cfg) = payload.supplier.config {
        crate::services::upstream_connector::reject_client_enc_in_supplier_config(cfg)?;
        guard_privileged_tls_mutation(Some(cfg), None, is_admin(&claims))?;
        if crate::services::upstream_connector::supplier_config_has_secrets_to_seal(cfg) {
            crate::services::root_package::ensure_root_material_keyring_for_write_raw(
                &state.cert_http_client,
                &state.cert_service.url,
                &state.cert_service.token,
            )
            .await?;
        }
    }
    let data = svc::dry_run(&state.db, state.connector_runtime.ssrf(), &payload).await?;
    Ok(ApiResponse::ok(data))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateConfigBody {
    pub config: serde_json::Value,
    pub upstream_url: String,
}

/// POST /api/v1/mgmt/suppliers/{id}/validate-config
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn validate_supplier_config(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(id): Path<String>,
    Json(body): Json<ValidateConfigBody>,
) -> Result<impl IntoResponse, ApiError> {
    if !is_business_admin(&claims) {
        return Err(ApiError::Forbidden);
    }
    crate::services::upstream_connector::reject_client_enc_in_supplier_config(&body.config)?;
    guard_privileged_tls_mutation(Some(&body.config), None, is_admin(&claims))?;
    let _supplier_id = uuid::Uuid::parse_str(&id)
        .map_err(|e| ApiError::validation(format!("供应商 ID 无效: {e}")))?;
    let validated = svc::validate_config_payload(
        state.connector_runtime.ssrf(),
        &body.config,
        &body.upstream_url,
    )
    .await?;
    Ok(ApiResponse::ok(serde_json::json!({
        "valid": true,
        "config": validated,
    })))
}
