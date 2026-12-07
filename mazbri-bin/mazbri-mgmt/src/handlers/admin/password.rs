use super::super::AppState;
use super::super::types::{ChangePasswordRequest, FirstLoginChangePasswordRequest};
use crate::audit::{AuditAction, AuditResourceType, create_audit_log, extract_client_ip};
use crate::error::ApiError;
use crate::middleware::auth::json_with_session_cookies;
use crate::response::ApiResponse;
use crate::services::admin;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn first_login_change_password(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::middleware::auth::AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<FirstLoginChangePasswordRequest>,
) -> Result<Response, ApiError> {
    let user_id = uuid::Uuid::parse_str(&claims.user_id)
        .map_err(|e| ApiError::internal(format!("Token 中的用户 ID 无效: {e}")))?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let data = admin::first_login_change_password(admin::FirstLoginChangePasswordParams {
        db: &state.admin_db,
        redis: &state.redis,
        jwt_secret: &state.auth_state.jwt_secret,
        password_policy_cache: &state.password_policy_cache,
        mfa_settings_cache: &state.mfa_settings_cache,
        jwt_expiration_secs: state.config.auth.jwt_expiration_secs,
        refresh_token_expiration_secs: state.config.auth.refresh_token_expiration_secs,
        claims: &claims,
        user_id,
        req: &req,
        client_ip: client_ip.as_deref(),
    })
    .await?;
    state.audit.log(create_audit_log(
        user_id,
        AuditAction::PasswordChangeFirstLogin,
        AuditResourceType::User,
        user_id.to_string(),
        Some(serde_json::json!({
            "username": claims.sub,
            "first_login": true,
            "auth_epoch_bumped": true,
        })),
        client_ip.clone(),
    ));
    if data.get("token").is_some() {
        let final_username = data
            .get("user")
            .and_then(|u| u.get("username"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&claims.sub);
        if let Err(e) = state
            .audit
            .log_critical(create_audit_log(
                user_id,
                AuditAction::UserLogin,
                AuditResourceType::User,
                user_id.to_string(),
                Some(serde_json::json!({
                    "username": final_username,
                    "role": claims.role,
                    "login_stage": "first_login_change_password",
                })),
                client_ip,
            ))
            .await
        {
            tracing::error!(
                "Failed to write critical audit log for login after first password change: {}",
                e
            );
        }
    }
    let refresh_max_age = data
        .get("refresh_max_age")
        .and_then(serde_json::Value::as_i64)
        .and_then(|secs| u64::try_from(secs).ok())
        .unwrap_or(state.config.auth.refresh_token_expiration_secs);
    Ok(json_with_session_cookies(data, Some(refresh_max_age)))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn change_password(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::middleware::auth::AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ChangePasswordRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = uuid::Uuid::parse_str(&claims.user_id)
        .map_err(|e| ApiError::internal(format!("Token 中的用户 ID 无效: {e}")))?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let data = admin::change_password(admin::ChangePasswordParams {
        db: &state.admin_db,
        redis: &state.redis,
        password_policy_cache: &state.password_policy_cache,
        user_id,
        sid: &claims.sid,
        client_ip: client_ip.as_deref(),
        req: &req,
    })
    .await?;
    crate::middleware::auth::invalidate_admin_subject_state(&state.redis, user_id).await;
    state.audit.log(create_audit_log(
        user_id,
        AuditAction::PasswordChange,
        AuditResourceType::User,
        user_id.to_string(),
        Some(serde_json::json!({
            "username": claims.sub,
            "auth_epoch_bumped": true,
        })),
        client_ip,
    ));
    Ok(ApiResponse::ok(data))
}
