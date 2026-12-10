use super::super::AppState;
use super::super::types::SystemSettingsUpdate;
use crate::audit::{AuditAction, AuditResourceType, create_audit_log, extract_client_ip};
use crate::error::ApiError;
use crate::middleware::auth::{AdminClaims, can_access_settings};
use crate::response::ApiResponse;
use crate::services::admin;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;
use tracing::info;
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_system_settings(
    State(state): State<AppState>,
    Extension(_claims): Extension<AdminClaims>,
) -> Result<impl IntoResponse, ApiError> {
    let data = admin::get_system_settings(&state.admin_db).await?;
    Ok(ApiResponse::ok(data))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_system_settings(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<SystemSettingsUpdate>,
) -> Result<Response, ApiError> {
    if !can_access_settings(&claims) {
        return Err(ApiError::Forbidden);
    }
    let mfa_check = if req.enable_audit_log == Some(false) {
        crate::handlers::mfa_guard::require_category_fresh(
            &state,
            &claims,
            crate::services::mfa::Category::Platform,
            60,
        )
        .await
    } else {
        crate::handlers::mfa_guard::require_category(
            &state,
            &claims,
            crate::services::mfa::Category::Platform,
        )
        .await
    };
    if let Err(response) = mfa_check {
        return Ok(*response);
    }
    info!("Updating system settings (by {})", claims.sub);
    let data = admin::update_system_settings(state.admin_db.clone(), &req).await?;
    if req.token_rate_limit_qps.is_some() || req.token_rate_limit_burst.is_some() {
        let current = admin::get_system_settings(&state.admin_db).await?;
        let qps = current
            .get("token_rate_limit_qps")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let burst = current
            .get("token_rate_limit_burst")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if let Err(error) =
            mazbri_core::config_watch::set_token_rate_limit_and_notify(&state.db, qps, burst).await
        {
            tracing::warn!(
                error = %error,
                token_rate_limit_qps = qps,
                token_rate_limit_burst = burst,
                "Failed to sync /auth/token IP rate-limit policy to platform database"
            );
        }
    }
    // 审计开关变更立即生效，且变更本身始终作为安全事件落库。
    state.audit.invalidate_settings().await;
    if req.enable_audit_log.is_some()
        || req.watermark_visible.is_some()
        || req.token_rate_limit_qps.is_some()
        || req.token_rate_limit_burst.is_some()
    {
        crate::audit::mark_security_event();
    }
    let client_ip = extract_client_ip(&headers, Some(addr));
    let audit_user_id = uuid::Uuid::parse_str(&claims.user_id).unwrap_or(uuid::Uuid::nil());
    state.audit.log(create_audit_log(
        audit_user_id,
        AuditAction::SettingsUpdate,
        AuditResourceType::System,
        Some("system".to_string()),
        Some(serde_json::json!({
            "scope": "system_settings",
            "changes": {
                "site_name": req.site_name,
                "tenant_gateway_url": req.tenant_gateway_url,
                "enable_audit_log": req.enable_audit_log,
                "watermark_visible": req.watermark_visible,
                "session_timeout": req.session_timeout,
                "token_rate_limit_qps": req.token_rate_limit_qps,
                "token_rate_limit_burst": req.token_rate_limit_burst,
            }
        })),
        client_ip,
    ));
    Ok(ApiResponse::ok(data).into_response())
}
