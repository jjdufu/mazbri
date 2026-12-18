use super::common::{
    MfaServiceErrorMode, authenticate_stage_token, consume_stage_token, get_mfa_service, ok_json,
    prepare_setup_artifacts_async, resign_bound_session, verify_totp_for_enable,
    write_required_enable, write_required_setup,
};
use crate::audit::{AuditAction, AuditService, user_audit};
use crate::handlers::types::AdminUser;
use crate::mfa::MfaServiceCache;
use crate::middleware::admin_token::TokenKind;
use crate::repositories::mfa as repo;
use crate::response::ApiResponse;
use crate::services::admin::issue_stage_token;
use axum::http::StatusCode;
use mazbri_core::redis::RedisClient;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{error, info};

pub struct RequiredSetupParams<'a> {
    pub pool: &'a PgPool,
    pub redis: &'a RedisClient,
    pub mfa_cache: &'a Arc<MfaServiceCache>,
    pub audit: &'a AuditService,
    pub jwt_secret: &'a str,
    pub temp_token: &'a str,
    pub client_ip: Option<String>,
}

/// 强制 MFA 设置第一步：校验 `mfa_setup` 临时令牌，生成 TOTP 密钥；
/// 旧临时令牌被消费，响应中返回一个新的 `mfa_setup` 令牌供 `required-enable` 使用。
pub async fn required_setup(params: RequiredSetupParams<'_>) -> axum::response::Response {
    let pool = params.pool;
    let (claims, user_id) = match authenticate_stage_token(
        params.redis,
        params.jwt_secret,
        params.temp_token,
        TokenKind::MfaSetup,
    )
    .await
    {
        Ok(authenticated) => authenticated,
        Err(response) => return *response,
    };
    let state = match repo::get_mfa_required_setup_state(pool, user_id).await {
        Ok(state) => state,
        Err(error) => {
            error!("Database error during MFA required setup: {}", error);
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
            crate::mfa_messages::ALREADY_ENABLED,
        );
    }
    if !state.mfa_required {
        return ApiResponse::err(StatusCode::BAD_REQUEST, crate::mfa_messages::NOT_REQUIRED);
    }
    let mfa_service =
        match get_mfa_service(params.mfa_cache, MfaServiceErrorMode::InternalError).await {
            Ok(service) => service,
            Err(response) => return *response,
        };
    let artifacts = match prepare_setup_artifacts_async(&mfa_service, &claims.sub, None).await {
        Ok(artifacts) => artifacts,
        Err(response) => return *response,
    };
    let stage_binding = crate::middleware::admin_token::SessionBinding::stage(claims.sid.clone());
    let Ok(next_token) = issue_stage_token(
        TokenKind::MfaSetup,
        &claims.sub,
        user_id,
        &state.role,
        crate::middleware::admin_token::SessionEpochs {
            auth_epoch: state.auth_epoch,
            revoked_epoch: state.revoked_epoch,
        },
        &stage_binding,
        params.jwt_secret,
    ) else {
        return ApiResponse::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::mfa_messages::FAILED_GENERATE_TOKEN,
        );
    };
    let consumed = match consume_stage_token(params.redis, &claims).await {
        Ok(consumed) => consumed,
        Err(response) => return *response,
    };
    if let Err(response) = write_required_setup(
        params.redis,
        pool,
        consumed,
        user_id,
        &artifacts.encrypted_secret,
        &artifacts.hashed_codes,
    )
    .await
    {
        return *response;
    }
    params.audit.log(user_audit(
        user_id,
        AuditAction::MfaRequiredSetup,
        Some(serde_json::json!({
            "action": "mfa_required_setup_initiated",
            "username": claims.sub,
        })),
        params.client_ip,
    ));
    info!("MFA required setup initiated for user: {}", claims.sub);
    ok_json(serde_json::json!({
        "secret": artifacts.secret,
        "qr_code_url": artifacts.qr_code_url,
        "backup_codes": artifacts.backup_codes,
        "temp_token": next_token,
        "totp_digits": artifacts.totp_digits,
    }))
}

pub struct RequiredEnableParams<'a> {
    pub pool: &'a PgPool,
    pub redis: &'a RedisClient,
    pub mfa_cache: &'a Arc<MfaServiceCache>,
    pub audit: &'a AuditService,
    pub jwt_secret: &'a str,
    pub jwt_expiration_secs: u64,
    pub refresh_token_expiration_secs: u64,
    pub temp_token: &'a str,
    pub totp_code: &'a str,
    pub client_ip: Option<String>,
}

async fn load_required_enable_state(
    pool: &PgPool,
    user_id: uuid::Uuid,
) -> Result<(repo::MfaRequiredEnableState, String), Box<axum::response::Response>> {
    let state = match repo::get_mfa_required_enable_state(pool, user_id).await {
        Ok(state) => state,
        Err(error) => {
            error!("Database error during MFA required enable: {}", error);
            return Err(Box::new(ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::DATABASE_ERROR,
            )));
        }
    };
    let Some(mut state) = state else {
        return Err(Box::new(ApiResponse::err(
            StatusCode::NOT_FOUND,
            crate::mfa_messages::USER_NOT_FOUND,
        )));
    };
    if state.mfa_enabled {
        return Err(Box::new(ApiResponse::err(
            StatusCode::BAD_REQUEST,
            crate::mfa_messages::ALREADY_ENABLED_SIMPLE,
        )));
    }
    if !state.mfa_required {
        return Err(Box::new(ApiResponse::err(
            StatusCode::BAD_REQUEST,
            crate::mfa_messages::NOT_REQUIRED,
        )));
    }
    let Some(encrypted_secret) = state.mfa_secret.take() else {
        return Err(Box::new(ApiResponse::err(
            StatusCode::BAD_REQUEST,
            crate::mfa_messages::REQUIRED_SETUP_NEEDED,
        )));
    };
    Ok((state, encrypted_secret))
}

async fn reload_and_verify_required_enable_session(
    pool: &PgPool,
    user_id: uuid::Uuid,
    expected_epochs: crate::middleware::admin_token::SessionEpochs,
) -> Result<crate::repositories::admin::AdminSessionStateRow, Box<axum::response::Response>> {
    let session_state =
        match crate::repositories::admin::get_admin_session_state(pool, user_id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                crate::audit::set_failure_reason("session_stale");
                crate::audit::mark_security_event();
                return Err(Box::new(ApiResponse::err(
                    StatusCode::UNAUTHORIZED,
                    crate::mfa_messages::INVALID_TEMP_TOKEN,
                )));
            }
            Err(error) => {
                error!("Database error rechecking account after required MFA enable: {error}");
                return Err(Box::new(ApiResponse::err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    crate::mfa_messages::DATABASE_ERROR,
                )));
            }
        };
    let now_dt = chrono::Utc::now();
    let locked = session_state.role != crate::middleware::auth::ROLE_SUPER_ADMIN
        && session_state
            .locked_until
            .is_some_and(|until| until > now_dt);
    if !session_state.is_active
        || locked
        || session_state.force_password_reset
        || session_state.auth_epoch != expected_epochs.auth_epoch
        || session_state.revoked_epoch != expected_epochs.revoked_epoch
    {
        crate::audit::set_failure_reason("session_stale");
        crate::audit::mark_security_event();
        return Err(Box::new(ApiResponse::err(
            StatusCode::UNAUTHORIZED,
            crate::mfa_messages::INVALID_TEMP_TOKEN,
        )));
    }
    Ok(session_state)
}

pub async fn required_enable(params: RequiredEnableParams<'_>) -> axum::response::Response {
    let pool = params.pool;
    let (claims, user_id) = match authenticate_stage_token(
        params.redis,
        params.jwt_secret,
        params.temp_token,
        TokenKind::MfaSetup,
    )
    .await
    {
        Ok(authenticated) => authenticated,
        Err(response) => return *response,
    };
    let (state, encrypted_secret) = match load_required_enable_state(pool, user_id).await {
        Ok(loaded) => loaded,
        Err(response) => return *response,
    };
    let mfa_service =
        match get_mfa_service(params.mfa_cache, MfaServiceErrorMode::InternalError).await {
            Ok(service) => service,
            Err(response) => return *response,
        };
    let step_at = match verify_totp_for_enable(
        &mfa_service,
        &encrypted_secret,
        params.totp_code,
        &claims.sub,
    ) {
        Ok(step_at) => step_at,
        Err(response) => return *response,
    };
    let consumed = match consume_stage_token(params.redis, &claims).await {
        Ok(consumed) => consumed,
        Err(response) => return *response,
    };
    let issued_at = chrono::Utc::now().timestamp();
    let changed_at =
        chrono::DateTime::from_timestamp(issued_at, 0).unwrap_or_else(chrono::Utc::now);
    let new_epochs =
        match write_required_enable(params.redis, pool, consumed, user_id, step_at, changed_at)
            .await
        {
            Ok(epochs) => epochs,
            Err(response) => return *response,
        };
    crate::middleware::auth::invalidate_admin_subject_state(params.redis, user_id).await;
    let session_state =
        match reload_and_verify_required_enable_session(pool, user_id, new_epochs).await {
            Ok(row) => row,
            Err(response) => return *response,
        };
    let _ = state.role;
    finish_required_enable(FinishRequiredEnable {
        params: &params,
        pool,
        claims: &claims,
        user_id,
        username: session_state.username,
        role: session_state.role,
        epochs: crate::middleware::admin_token::SessionEpochs {
            auth_epoch: session_state.auth_epoch,
            revoked_epoch: session_state.revoked_epoch,
        },
        created_at: state.created_at,
        issued_at,
    })
    .await
}

struct FinishRequiredEnable<'a> {
    params: &'a RequiredEnableParams<'a>,
    pool: &'a PgPool,
    claims: &'a crate::middleware::auth::AdminClaims,
    user_id: uuid::Uuid,
    username: String,
    role: String,
    epochs: crate::middleware::admin_token::SessionEpochs,
    created_at: chrono::DateTime<chrono::Utc>,
    issued_at: i64,
}

async fn finish_required_enable(args: FinishRequiredEnable<'_>) -> axum::response::Response {
    let session_timeout_secs = crate::services::admin::resolve_session_timeout_secs(
        args.pool,
        args.params.refresh_token_expiration_secs,
    )
    .await;
    let refresh_ttl = i64::try_from(session_timeout_secs)
        .unwrap_or(i64::MAX)
        .max(1);
    let sxp = args.issued_at.saturating_add(refresh_ttl);
    let session_claims = crate::middleware::auth::AdminClaims {
        sub: args.username.clone(),
        role: args.role.clone(),
        auth_epoch: args.epochs.auth_epoch,
        revoked_epoch: args.epochs.revoked_epoch,
        ..args.claims.clone()
    };
    let resigned = match resign_bound_session(
        &session_claims,
        args.epochs,
        args.params.jwt_secret,
        args.params.jwt_expiration_secs,
        sxp,
        args.issued_at,
    ) {
        Ok(resigned) => resigned,
        Err(_response) => {
            error!("failed to issue session after required MFA enable");
            return ApiResponse::err(
                StatusCode::UNAUTHORIZED,
                crate::mfa_messages::INVALID_TEMP_TOKEN,
            );
        }
    };
    args.params.audit.log(user_audit(
        args.user_id,
        AuditAction::MfaRequiredEnable,
        Some(serde_json::json!({
            "action": "mfa_required_enabled",
            "username": args.username,
        })),
        args.params.client_ip.clone(),
    ));
    if let Err(e) = args
        .params
        .audit
        .log_critical(user_audit(
            args.user_id,
            AuditAction::UserLogin,
            Some(serde_json::json!({
                "username": args.username,
                "role": args.role,
                "login_stage": "mfa_required_enable",
            })),
            args.params.client_ip.clone(),
        ))
        .await
    {
        error!(
            "Failed to write critical audit log for login after required MFA enable: {}",
            e
        );
    }
    info!("MFA required enabled for user: {}", args.username);
    let password_changed_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT password_changed_at FROM admin_users WHERE id = $1")
            .bind(args.user_id)
            .fetch_optional(args.pool)
            .await
            .ok()
            .flatten();
    let policy = crate::services::password_policy::PasswordPolicy::load_from_db(args.pool).await;
    let (password_expiry_warning, password_expires_in_days) =
        policy.expiry_warning_hint(password_changed_at);
    let user = AdminUser {
        id: args.claims.user_id.clone(),
        username: args.username,
        role: args.role,
        created_at: args.created_at.to_rfc3339(),
        password_expiry_warning,
        password_expires_in_days,
    };
    crate::middleware::auth::json_with_session_cookies(
        serde_json::json!({
            "message": crate::mfa_messages::ENABLED_SUCCESS,
            "messageKey": "api.mfa.enabled_success",
            "token": resigned.access_token,
            "refresh_token": resigned.refresh_token,
            "expires_in": resigned.expires_in,
            "user": user,
        }),
        Some(resigned.refresh_max_age),
    )
}
