use super::common::{
    MfaServiceErrorMode, commit_voluntary_enable, get_mfa_service, guard_session_rotation,
    resign_bound_session, revoke_old_refresh, verify_totp_for_enable,
};
use crate::audit::{AuditAction, AuditService, user_audit};
use crate::mfa::MfaServiceCache;
use crate::repositories::mfa as repo;
use crate::response::ApiResponse;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::info;
pub struct EnableParams<'a> {
    pub pool: &'a PgPool,
    pub redis: &'a mazbri_core::redis::RedisClient,
    pub mfa_cache: &'a Arc<MfaServiceCache>,
    pub audit: &'a AuditService,
    pub claims: &'a crate::middleware::auth::AdminClaims,
    pub jwt_secret: &'a str,
    pub access_ttl_fallback: u64,
    pub totp_code: &'a str,
    pub refresh_token: Option<&'a str>,
    pub client_ip: Option<String>,
}

pub async fn enable(params: EnableParams<'_>) -> axum::response::Response {
    let EnableParams {
        pool,
        redis,
        mfa_cache,
        audit,
        claims,
        jwt_secret,
        access_ttl_fallback,
        totp_code,
        refresh_token,
        client_ip,
    } = params;
    let Ok(user_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return crate::error::ApiError::Unauthorized.into_response();
    };
    let username = claims.sub.as_str();
    let state = match repo::get_mfa_setup_state(pool, user_id).await {
        Ok(state) => state,
        Err(error) => {
            tracing::error!("Database error during MFA enable: {}", error);
            return ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::DATABASE_ERROR,
            );
        }
    };
    let Some(state) = state else {
        return ApiResponse::err(StatusCode::NOT_FOUND, crate::mfa_messages::USER_NOT_FOUND);
    };
    if state.mfa_enabled {
        return ApiResponse::err(
            StatusCode::BAD_REQUEST,
            crate::mfa_messages::ALREADY_ENABLED_SIMPLE,
        );
    }
    let Some(encrypted_secret) = state.mfa_secret else {
        return ApiResponse::err(StatusCode::BAD_REQUEST, crate::mfa_messages::NOT_SETUP);
    };
    let issued_at = chrono::Utc::now().timestamp();
    let rotation = match guard_session_rotation(claims, refresh_token, jwt_secret, issued_at) {
        Ok(rotation) => rotation,
        Err(response) => return *response,
    };
    let mfa_service = match get_mfa_service(mfa_cache, MfaServiceErrorMode::InternalError).await {
        Ok(service) => service,
        Err(response) => return *response,
    };
    let step_at = match verify_totp_for_enable(&mfa_service, &encrypted_secret, totp_code, username)
    {
        Ok(step_at) => step_at,
        Err(response) => return *response,
    };
    let changed_at =
        chrono::DateTime::from_timestamp(issued_at, 0).unwrap_or_else(chrono::Utc::now);
    let new_epochs = match commit_voluntary_enable(pool, user_id, step_at, changed_at).await {
        Ok(epochs) => epochs,
        Err(response) => return *response,
    };
    crate::middleware::auth::invalidate_admin_subject_state(redis, user_id).await;
    finish_enabled_session(FinishEnable {
        redis,
        audit,
        claims,
        epochs: new_epochs,
        jwt_secret,
        access_ttl_fallback,
        old_refresh: &rotation.old_refresh,
        client_ip,
        user_id,
        username,
        issued_at,
        sxp: rotation.sxp,
        digits: mfa_service.config().digits,
    })
    .await
}

struct FinishEnable<'a> {
    redis: &'a mazbri_core::redis::RedisClient,
    audit: &'a AuditService,
    claims: &'a crate::middleware::auth::AdminClaims,
    epochs: crate::middleware::admin_token::SessionEpochs,
    jwt_secret: &'a str,
    access_ttl_fallback: u64,
    old_refresh: &'a crate::middleware::auth::AdminClaims,
    client_ip: Option<String>,
    user_id: uuid::Uuid,
    username: &'a str,
    issued_at: i64,
    sxp: i64,
    digits: u32,
}

async fn finish_enabled_session(params: FinishEnable<'_>) -> axum::response::Response {
    let resigned = match resign_bound_session(
        params.claims,
        params.epochs,
        params.jwt_secret,
        params.access_ttl_fallback,
        params.sxp,
        params.issued_at,
    ) {
        Ok(resigned) => resigned,
        Err(response) => return *response,
    };
    revoke_old_refresh(params.redis, params.old_refresh, params.issued_at).await;
    params.audit.log(user_audit(
        params.user_id,
        AuditAction::MfaEnable,
        Some(serde_json::json!({
            "action": "mfa_enabled",
            "username": params.username,
            "sid": params.claims.sid,
        })),
        params.client_ip,
    ));
    info!("MFA enabled for user: {}", params.username);
    crate::middleware::auth::json_with_session_cookies(
        serde_json::json!({
            "message": crate::mfa_messages::ENABLED_SUCCESS,
            "messageKey": "api.mfa.enabled_success",
            "token": resigned.access_token,
            "refresh_token": resigned.refresh_token,
            "expires_in": resigned.expires_in,
            "totp_digits": params.digits,
        }),
        Some(resigned.refresh_max_age),
    )
}
