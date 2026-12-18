use super::common::{
    MfaServiceErrorMode, get_mfa_service, hash_backup_codes_async, ok_json,
    prepare_setup_artifacts_async, store_setup_artifacts,
};
use crate::audit::{AuditAction, AuditService, user_audit};
use crate::mfa::MfaServiceCache;
use crate::repositories::mfa as repo;
use crate::response::ApiResponse;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{error, info};
pub struct SetupParams<'a> {
    pub pool: &'a PgPool,
    pub redis: &'a mazbri_core::redis::RedisClient,
    pub password_policy_cache: &'a crate::services::PasswordPolicyCache,
    pub mfa_cache: &'a Arc<MfaServiceCache>,
    pub mfa_settings_cache: &'a crate::services::MfaSettingsCache,
    pub audit: &'a AuditService,
    pub user_id: uuid::Uuid,
    pub user_id_str: &'a str,
    pub user_role: &'a str,
    pub username: &'a str,
    pub sid: &'a str,
    pub current_password: &'a str,
    pub totp_issuer: Option<&'a str>,
    pub client_ip: Option<String>,
}

async fn persist_default_totp_issuer_if_changed(
    pool: &PgPool,
    mfa_cache: &Arc<MfaServiceCache>,
    mfa_settings_cache: &crate::services::MfaSettingsCache,
    user_role: &str,
    user_id_str: &str,
    current_issuer: &str,
    custom_issuer: Option<&str>,
) {
    if user_role != "R_ADMIN" {
        return;
    }
    let Some(issuer_val) = custom_issuer else {
        return;
    };
    if issuer_val == current_issuer {
        return;
    }
    match crate::repositories::mfa_settings::update_mfa_settings(
        pool,
        crate::repositories::mfa_settings::UpdateMfaSettingsParams {
            totp_issuer: Some(issuer_val.to_string()),
            totp_digits: None,
            totp_period: None,
            backup_codes_count: None,
            updated_by: user_id_str,
        },
    )
    .await
    {
        Ok(_) => {
            mfa_settings_cache.invalidate().await;
            mfa_cache.invalidate().await;
        }
        Err(error) => {
            error!(
                "Failed to persist default MFA issuer during setup: {}",
                error
            );
        }
    }
}

pub async fn setup(params: SetupParams<'_>) -> axum::response::Response {
    let SetupParams {
        pool,
        redis,
        password_policy_cache,
        mfa_cache,
        mfa_settings_cache,
        audit,
        user_id,
        user_id_str,
        user_role,
        username,
        sid,
        current_password,
        totp_issuer,
        client_ip,
    } = params;
    if let Some(raw_issuer) = totp_issuer
        && let Some(err_resp) =
            crate::services::mfa_settings_service::validate_totp_issuer(raw_issuer)
    {
        return err_resp;
    }
    let state = match repo::get_mfa_setup_state(pool, user_id).await {
        Ok(state) => state,
        Err(error) => {
            error!("Database error during MFA setup: {}", error);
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
            crate::mfa_messages::ALREADY_ENABLED_DISABLE,
        );
    }
    if let Err(response) = verify_current_password(
        pool,
        redis,
        password_policy_cache,
        user_id,
        sid,
        client_ip.as_deref(),
        current_password,
    )
    .await
    {
        return *response;
    }
    let mfa_service =
        match get_mfa_service(mfa_cache, MfaServiceErrorMode::ServerNotConfigured).await {
            Ok(service) => service,
            Err(response) => return *response,
        };
    let custom_issuer = totp_issuer.map(str::trim).filter(|v| !v.is_empty());
    let artifacts = match prepare_setup_artifacts_async(&mfa_service, username, custom_issuer).await
    {
        Ok(artifacts) => artifacts,
        Err(response) => return *response,
    };
    persist_default_totp_issuer_if_changed(
        pool,
        mfa_cache,
        mfa_settings_cache,
        user_role,
        user_id_str,
        &mfa_service.config().issuer,
        custom_issuer,
    )
    .await;
    if let Err(response) = store_setup_artifacts(pool, user_id, &artifacts).await {
        return *response;
    }
    audit.log(user_audit(
        user_id,
        AuditAction::MfaSetup,
        Some(serde_json::json!(
            { "action" : "mfa_setup_initiated", "username" : username, }
        )),
        client_ip.clone(),
    ));
    info!("MFA setup initiated for user: {}", username);
    ok_json(serde_json::json!(
        { "secret" : artifacts.secret, "qr_code_url" : artifacts.qr_code_url,
        "backup_codes" : artifacts.backup_codes, "totp_digits" : artifacts
        .totp_digits }
    ))
}
async fn verify_current_password(
    pool: &PgPool,
    redis: &mazbri_core::redis::RedisClient,
    password_policy_cache: &crate::services::PasswordPolicyCache,
    user_id: uuid::Uuid,
    sid: &str,
    client_ip: Option<&str>,
    current_password: &str,
) -> Result<(), Box<axum::response::Response>> {
    if let Err(err) = crate::services::admin::check_credential_verify_rate_limit(
        redis,
        "mfa_setup",
        sid,
        client_ip,
    )
    .await
    {
        return Err(Box::new(err.into_response()));
    }
    let user = match crate::repositories::admin::get_admin_user_by_id(pool, user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            return Err(Box::new(ApiResponse::err(
                StatusCode::NOT_FOUND,
                crate::mfa_messages::USER_NOT_FOUND,
            )));
        }
        Err(error) => {
            error!("Database error during MFA setup password check: {error}");
            return Err(Box::new(ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::DATABASE_ERROR,
            )));
        }
    };
    let locked = match sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
        "SELECT locked_until FROM admin_users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    {
        Ok(row) => row.flatten(),
        Err(error) => {
            error!("Database error reading account lock during MFA setup: {error}");
            return Err(Box::new(ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::DATABASE_ERROR,
            )));
        }
    };
    if locked.is_some_and(|until| until > chrono::Utc::now()) {
        crate::audit::set_failure_reason("account_locked");
        return Err(Box::new(
            crate::error::ApiError::validation("账户已锁定，请稍后再试".to_string())
                .into_response(),
        ));
    }
    let Some(hash) = user.password_hash.clone() else {
        return Err(Box::new(ApiResponse::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::mfa_messages::INTERNAL_ERROR,
        )));
    };
    let password_bytes = current_password.as_bytes().to_vec();
    let verified_ok = match mazbri_core::panic_policy::spawn_blocking_recoverable(move || {
        mazbri_auth::constant_time_argon2_verify(&password_bytes, &hash).is_ok()
    })
    .await
    {
        Ok(Ok(matched)) => matched,
        Ok(Err(panic_err)) => {
            tracing::error!(error = %panic_err, "MFA setup password verification panicked");
            return Err(Box::new(ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::INTERNAL_ERROR,
            )));
        }
        Err(join_err) => {
            tracing::error!(error = %join_err, "MFA setup password verification task failed");
            return Err(Box::new(ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::INTERNAL_ERROR,
            )));
        }
    };
    if !verified_ok {
        return Err(record_setup_password_failure(
            pool,
            redis,
            password_policy_cache,
            user_id,
            &user.role,
            sid,
            client_ip,
        )
        .await);
    }
    crate::services::admin::clear_credential_verify_failures(redis, "mfa_setup", sid).await;
    Ok(())
}

async fn record_setup_password_failure(
    pool: &PgPool,
    redis: &mazbri_core::redis::RedisClient,
    password_policy_cache: &crate::services::PasswordPolicyCache,
    user_id: uuid::Uuid,
    role: &str,
    sid: &str,
    client_ip: Option<&str>,
) -> Box<axum::response::Response> {
    crate::services::admin::record_credential_verify_failure(redis, "mfa_setup", sid, client_ip)
        .await;
    let policy = password_policy_cache.get().await;
    if role != crate::middleware::auth::ROLE_SUPER_ADMIN {
        match crate::repositories::admin::record_login_failure_outcome(
            pool,
            user_id,
            policy.max_login_attempts,
            i64::from(policy.lockout_duration_minutes),
        )
        .await
        {
            Ok(Some(updated))
                if updated
                    .locked_until
                    .is_some_and(|until| until > chrono::Utc::now()) =>
            {
                crate::middleware::auth::invalidate_admin_subject_state(redis, user_id).await;
            }
            Ok(_) => {}
            Err(error) => {
                error!("failed to record setup password failure: {error}");
                return Box::new(ApiResponse::err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    crate::mfa_messages::DATABASE_ERROR,
                ));
            }
        }
    }
    crate::audit::set_failure_reason("invalid_password");
    Box::new(crate::error::ApiError::validation("当前密码不正确".to_string()).into_response())
}

pub async fn regenerate_backup_codes(
    pool: &PgPool,
    mfa_cache: &Arc<MfaServiceCache>,
    audit: &AuditService,
    user_id: uuid::Uuid,
    username: &str,
    client_ip: Option<String>,
) -> axum::response::Response {
    let mfa_enabled = match repo::is_mfa_enabled(pool, user_id).await {
        Ok(value) => value,
        Err(error) => {
            error!("Database error during backup codes regeneration: {}", error);
            return ApiResponse::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::mfa_messages::DATABASE_ERROR,
            );
        }
    };
    let Some(true) = mfa_enabled else {
        return ApiResponse::err(StatusCode::NOT_FOUND, crate::mfa_messages::USER_NOT_FOUND);
    };
    let mfa_service = match get_mfa_service(mfa_cache, MfaServiceErrorMode::InternalError).await {
        Ok(service) => service,
        Err(response) => return *response,
    };
    let backup_codes = mfa_service.generate_backup_codes();
    let hashed_codes = match hash_backup_codes_async(
        &mfa_service,
        &backup_codes,
        crate::mfa_messages::FAILED_BACKUP_CODES,
    )
    .await
    {
        Ok(codes) => codes,
        Err(response) => return *response,
    };

    if let Err(error) = repo::update_backup_codes(pool, user_id, &hashed_codes).await {
        error!("Failed to update backup codes: {}", error);
        return ApiResponse::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::mfa_messages::FAILED_UPDATE_BACKUP,
        );
    }
    audit.log(user_audit(
        user_id,
        AuditAction::MfaRegenerateCodes,
        Some(serde_json::json!(
            { "action" : "mfa_backup_codes_regenerated", "username" :
            username, }
        )),
        client_ip,
    ));
    info!("Backup codes regenerated for user: {}", username);
    ok_json(serde_json::json!({ "backup_codes" : backup_codes }))
}
