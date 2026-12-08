use super::auth_flow::{
    check_credential_verify_rate_limit, clear_credential_verify_failures, generate_admin_jwt,
    record_credential_verify_failure,
};
use crate::error::ApiError;
use crate::handlers::types::{AdminUser, ChangePasswordRequest, FirstLoginChangePasswordRequest};
use crate::middleware::admin_token::{self, SessionBinding, SessionEpochs};
use crate::middleware::auth::{AdminClaims, ROLE_SUPER_ADMIN, invalidate_admin_subject_state};
use crate::repositories::admin as repo;
use crate::services::{MfaSettingsCache, PasswordPolicyCache};
use chrono::Utc;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::panic_policy::spawn_blocking_recoverable;
use mazbri_core::redis::RedisClient;
use sqlx::PgPool;
use tracing::{error, info, warn};
/// 校验首次登录时可选的新用户名；返回需写入的用户名（去除首尾空白）。
async fn validate_new_username<'a>(
    db: &PgPool,
    current_user_id: uuid::Uuid,
    role: &str,
    new_username: Option<&'a str>,
) -> Result<Option<&'a str>, ApiError> {
    let Some(new_uname) = new_username else {
        return Ok(None);
    };
    let trimmed = new_uname.trim();
    if trimmed.is_empty() {
        return Err(ApiError::validation("新用户名不能为空".to_string()));
    }
    if role != "R_ADMIN" {
        return Err(ApiError::validation("只有管理员能修改用户名".to_string()));
    }
    if trimmed.len() < 3 || trimmed.len() > 50 {
        return Err(ApiError::validation(
            "用户名长度必须在 3 到 50 个字符之间".to_string(),
        ));
    }
    let existing_user = repo::get_admin_user_by_username(db, trimmed)
        .await
        .map_err(|e| {
            error!("Failed to query user by username: {}", e);
            ApiError::internal("查询用户失败".to_string())
        })?;
    if existing_user.is_some_and(|existing| existing.id != current_user_id) {
        return Err(ApiError::validation("用户名已被占用".to_string()));
    }
    Ok(Some(trimmed))
}

/// 强制改密（首次登录）参数。
pub struct FirstLoginChangePasswordParams<'a> {
    pub db: &'a PgPool,
    pub redis: &'a RedisClient,
    pub jwt_secret: &'a str,
    pub password_policy_cache: &'a PasswordPolicyCache,
    pub mfa_settings_cache: &'a MfaSettingsCache,
    pub jwt_expiration_secs: u64,
    pub refresh_token_expiration_secs: u64,
    /// 中间件已按 `password_reset` 类型校验过的临时令牌声明。
    pub claims: &'a AdminClaims,
    pub user_id: uuid::Uuid,
    pub req: &'a FirstLoginChangePasswordRequest,
    pub client_ip: Option<&'a str>,
}

/// 强制改密成功后：若账号需要 MFA，返回 MFA 阶段响应（新的一次性临时令牌），
/// 否则签发正式访问令牌。改密本身不能跳过 MFA。
async fn post_password_change_stage(
    params: &FirstLoginChangePasswordParams<'_>,
    final_username: &str,
) -> Result<Option<serde_json::Value>, ApiError> {
    let user_row = repo::get_admin_user_by_username(params.db, final_username)
        .await
        .map_err(|e| {
            error!("Failed to reload user after password change: {}", e);
            ApiError::internal("内部服务器错误".to_string())
        })?
        .ok_or_else(|| ApiError::internal("内部服务器错误".to_string()))?;
    let mfa_settings = params.mfa_settings_cache.get().await;
    let binding = SessionBinding::stage(params.claims.sid.clone());
    let stage =
        super::auth_flow::determine_mfa(&user_row, &mfa_settings, &binding, params.jwt_secret)?;
    Ok(stage.map(|mut value| {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("password_changed".to_string(), serde_json::json!(true));
        }
        value
    }))
}

async fn verify_first_login_current_password(
    db: &PgPool,
    redis: &RedisClient,
    sid: &str,
    client_ip: Option<&str>,
    user_row: &repo::AdminUserPasswordRow,
    current_password: &str,
    policy: &crate::services::PasswordPolicy,
) -> Result<(), ApiError> {
    check_credential_verify_rate_limit(redis, "first_login_password", sid, client_ip).await?;
    if !user_row.is_active {
        return Err(ApiError::Forbidden);
    }
    if !user_row.force_password_reset {
        return Err(ApiError::validation(
            "不需要修改密码。请使用正常登录".to_string(),
        ));
    }
    let Some(ref admin_password_hash) = user_row.password_hash else {
        error!(
            "首次登录修改密码时用户 {} 在数据库中没有 password_hash",
            user_row.username
        );
        return Err(ApiError::internal("服务器配置错误".to_string()));
    };
    let hash_owned = admin_password_hash.clone();
    let current_password_bytes = current_password.as_bytes().to_vec();
    let password_valid = spawn_blocking_recoverable(move || {
        mazbri_auth::constant_time_argon2_verify(&current_password_bytes, &hash_owned).is_ok()
    })
    .await
    .map_err(|e| ApiError::internal(format!("密码校验任务异常: {e}")))?
    .map_err(|e| ApiError::internal(format!("密码校验异常: {e}")))?;
    if !password_valid {
        record_credential_verify_failure(redis, "first_login_password", sid, client_ip).await;
        if user_row.role != ROLE_SUPER_ADMIN {
            match repo::record_login_failure_outcome(
                db,
                user_row.id,
                policy.max_login_attempts,
                i64::from(policy.lockout_duration_minutes),
            )
            .await
            {
                Ok(Some(updated))
                    if updated.locked_until.is_some_and(|until| until > Utc::now()) =>
                {
                    invalidate_admin_subject_state(redis, user_row.id).await;
                }
                Ok(_) => {}
                Err(e) => {
                    error!(
                        "Failed to record first-login password failure for {}: {e}",
                        user_row.id
                    );
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        return Err(ApiError::validation("用户名或密码无效".to_string()));
    }
    clear_credential_verify_failures(redis, "first_login_password", sid).await;
    Ok(())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn first_login_change_password(
    params: FirstLoginChangePasswordParams<'_>,
) -> Result<serde_json::Value, ApiError> {
    let db = params.db;
    let user_id = params.user_id;
    let req = params.req;
    let policy = params.password_policy_cache.get().await;
    let validation = policy.validate(&req.new_password);
    if !validation.is_valid {
        let error_message = validation
            .errors
            .first()
            .cloned()
            .unwrap_or_else(|| "密码不符合要求".to_string());
        return Err(ApiError::validation(error_message));
    }
    let user_row = match repo::get_admin_user_by_id(db, user_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            return Err(ApiError::validation("用户名或密码无效".to_string()));
        }
        Err(e) => {
            error!("Database error during password change: {}", e);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            return Err(ApiError::internal("内部服务器错误".to_string()));
        }
    };
    verify_first_login_current_password(
        db,
        params.redis,
        &params.claims.sid,
        params.client_ip,
        &user_row,
        &req.current_password,
        &policy,
    )
    .await?;
    let passed_username =
        validate_new_username(db, user_row.id, &user_row.role, req.new_username.as_deref()).await?;
    let final_username = passed_username.map_or_else(|| user_row.username.clone(), str::to_string);

    if req.new_password == req.current_password {
        return Err(ApiError::validation("新密码不能与当前密码相同".to_string()));
    }
    policy
        .check_password_reuse(
            db,
            user_id,
            &req.new_password,
            user_row.password_hash.as_deref(),
        )
        .await?;
    let new_password_hash = hash_new_password_async(&req.new_password).await?;
    commit_first_login_password_reset(
        db,
        params.redis,
        params.claims,
        user_id,
        passed_username,
        &new_password_hash,
    )
    .await?;
    invalidate_admin_subject_state(params.redis, user_id).await;
    if let Err(error) = policy
        .record_password_history(db, user_id, &new_password_hash)
        .await
    {
        warn!("Failed to record password history: {error}");
    }
    let user = AdminUser {
        id: user_id.to_string(),
        username: final_username,
        role: user_row.role.clone(),
        created_at: user_row.created_at.to_rfc3339(),
        password_expiry_warning: Some(false),
        password_expires_in_days: None,
    };
    info!("首次登录修改密码成功: {}", user_row.username);
    match finish_first_login(&params, user).await {
        Ok(value) => Ok(value),
        Err(error) => {
            error!("first-login post-commit stage failed: {error}");
            crate::audit::set_failure_reason("password_reset_post_commit_failed");
            Err(ApiError::Unauthorized)
        }
    }
}

/// 校验已经通过之后：消费 `password_reset` 令牌并做 CAS 更新。
///
/// # Errors
///
/// Redis 不可用返回 503；令牌已用返回 401；CAS 未命中返回 401 且不回滚；
/// 确定未提交的写库错误回滚后返回 400（唯一键）或 500；结果未决返回 401 且不回滚。
pub(crate) async fn commit_first_login_password_reset(
    db: &PgPool,
    redis: &RedisClient,
    claims: &AdminClaims,
    user_id: uuid::Uuid,
    new_username: Option<&str>,
    new_password_hash: &str,
) -> Result<(), ApiError> {
    let consumed = match admin_token::consume_temporary(redis, claims).await {
        Ok(consumed) => consumed,
        Err(rejection) => return Err(rejection_to_api_error(rejection)),
    };
    let mut conn = match db.acquire().await {
        Ok(conn) => conn,
        Err(error) => {
            let failure = admin_token::StageWriteFailure::from_acquire(error);
            admin_token::settle_stage_token(consumed, true, redis).await;
            error!(
                "Failed to acquire connection for first-login password reset: {}",
                failure.error()
            );
            return Err(ApiError::internal("更新密码失败".to_string()));
        }
    };
    let cas = repo::complete_first_login_password_reset(
        &mut conn,
        user_id,
        new_username,
        new_password_hash,
    )
    .await;
    drop(conn);
    match cas {
        Ok(true) => {
            consumed.retain();
        }
        Ok(false) => {
            consumed.retain();
            crate::audit::set_failure_reason("password_reset_not_required");
            return Err(ApiError::Unauthorized);
        }
        Err(error) => {
            return fail_first_login_write(consumed, error, redis).await;
        }
    }
    Ok(())
}

async fn fail_first_login_write(
    consumed: admin_token::ConsumedTemporaryToken,
    error: sqlx::Error,
    redis: &RedisClient,
) -> Result<(), ApiError> {
    let failure = admin_token::classify_acquired_execute_error(error);
    let rollback = matches!(failure, admin_token::StageWriteFailure::Uncommitted(_));
    let unique = failure
        .error()
        .as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation);
    admin_token::settle_stage_token(consumed, rollback, redis).await;
    if rollback && unique {
        return Err(ApiError::validation("用户名已被占用".to_string()));
    }
    if rollback {
        error!(
            "Failed to update password on first login: {}",
            failure.error()
        );
        return Err(ApiError::internal("更新密码失败".to_string()));
    }
    error!(
        "Indeterminate password update on first login: {}",
        failure.error()
    );
    crate::audit::set_failure_reason("password_update_indeterminate");
    Err(ApiError::Unauthorized)
}

fn rejection_to_api_error(rejection: admin_token::TokenRejection) -> ApiError {
    crate::audit::set_failure_reason(rejection.reason());
    if matches!(
        rejection,
        admin_token::TokenRejection::TypeMismatch | admin_token::TokenRejection::Revoked
    ) {
        crate::audit::mark_security_event();
    }
    if rejection == admin_token::TokenRejection::CheckUnavailable {
        ApiError::Core(mazbri_core::CoreError::ServiceUnavailable {
            service: "token revocation store".to_string(),
        })
    } else {
        ApiError::Unauthorized
    }
}

/// 改密完成后的下一阶段：需要 MFA 时进入 MFA 阶段，否则签发正式访问令牌。
async fn finish_first_login(
    params: &FirstLoginChangePasswordParams<'_>,
    user: AdminUser,
) -> Result<serde_json::Value, ApiError> {
    if let Some(stage) = post_password_change_stage(params, &user.username).await? {
        return Ok(stage);
    }
    let session_state = repo::get_admin_session_state(params.db, params.user_id)
        .await
        .map_err(|e| {
            error!("Failed to reload session state after password reset: {e}");
            ApiError::internal("内部服务器错误".to_string())
        })?
        .ok_or(ApiError::Unauthorized)?;
    let issued_at = Utc::now().timestamp();
    let session_timeout_secs = super::auth_flow::resolve_session_timeout_secs(
        params.db,
        params.refresh_token_expiration_secs,
    )
    .await;
    let binding = SessionBinding {
        sid: params.claims.sid.clone(),
        sxp: Some(issued_at.saturating_add(i64::saturating_from(session_timeout_secs).max(1))),
    };
    let access_ttl = super::auth_flow::resolve_access_token_expiration_secs(
        params.db,
        params.jwt_expiration_secs,
    )
    .await;
    let epochs = SessionEpochs {
        auth_epoch: session_state.auth_epoch,
        revoked_epoch: session_state.revoked_epoch,
    };
    let token = generate_admin_jwt(
        &session_state.username,
        &user.id,
        &session_state.role,
        epochs,
        &binding,
        params.jwt_secret,
        i64::saturating_from(access_ttl),
        issued_at,
    )
    .map_err(|e| {
        error!("Failed to generate admin JWT: {}", e);
        ApiError::internal("生成认证令牌失败".to_string())
    })?;
    let refresh = super::auth_flow::issue_refresh_token(
        &session_state.username,
        &user.id,
        &session_state.role,
        epochs,
        &binding,
        params.jwt_secret,
        issued_at,
    )
    .map_err(|e| {
        error!("Failed to generate refresh JWT: {}", e);
        ApiError::internal("生成刷新令牌失败".to_string())
    })?;
    Ok(serde_json::json!(
        { "user" : user, "token" : token.token, "refresh_token" : refresh.token,
        "expires_in" : token.exp.saturating_sub(token.iat).max(1),
        "refresh_max_age" : refresh.exp.saturating_sub(refresh.iat).max(1),
        "message" : "密码修改成功" }
    ))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub struct ChangePasswordParams<'a> {
    pub db: &'a PgPool,
    pub redis: &'a RedisClient,
    pub password_policy_cache: &'a PasswordPolicyCache,
    pub user_id: uuid::Uuid,
    pub sid: &'a str,
    pub client_ip: Option<&'a str>,
    pub req: &'a ChangePasswordRequest,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn change_password(
    params: ChangePasswordParams<'_>,
) -> Result<serde_json::Value, ApiError> {
    let ChangePasswordParams {
        db,
        redis,
        password_policy_cache,
        user_id,
        sid,
        client_ip,
        req,
    } = params;
    check_credential_verify_rate_limit(redis, "change_password", sid, client_ip).await?;
    if req.new_password != req.confirm_password {
        return Err(ApiError::validation("新密码与确认密码不匹配".to_string()));
    }
    let policy = password_policy_cache.get().await;
    let validation = policy.validate(&req.new_password);
    if !validation.is_valid {
        let error_message = validation
            .errors
            .first()
            .cloned()
            .unwrap_or_else(|| "密码不符合要求".to_string());
        return Err(ApiError::validation(error_message));
    }
    let user_row = match repo::get_admin_user_basic_by_id(db, user_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return Err(ApiError::not_found("user".to_string(), String::new()));
        }
        Err(e) => {
            error!("Database error during password change: {}", e);
            return Err(ApiError::internal("查询用户失败".to_string()));
        }
    };
    let Some(admin_password_hash) = user_row.password_hash else {
        error!(
            "No password_hash in database for user: {}",
            user_row.username
        );
        return Err(ApiError::internal("服务器配置错误".to_string()));
    };
    let current_password_bytes = req.current_password.as_bytes().to_vec();
    let verify_password_hash = admin_password_hash.clone();
    let password_valid = spawn_blocking_recoverable(move || {
        mazbri_auth::constant_time_argon2_verify(&current_password_bytes, &verify_password_hash)
            .is_ok()
    })
    .await
    .map_err(|e| ApiError::internal(format!("密码校验任务异常: {e}")))?
    .map_err(|e| ApiError::internal(format!("密码校验异常: {e}")))?;
    if !password_valid {
        handle_password_change_failure(db, redis, &policy, user_id, &user_row.role, sid, client_ip)
            .await;
        return Err(ApiError::validation("当前密码不正确".to_string()));
    }
    clear_credential_verify_failures(redis, "change_password", sid).await;
    if req.new_password == req.current_password {
        return Err(ApiError::validation("新密码不能与当前密码相同".to_string()));
    }
    policy
        .check_password_reuse(db, user_id, &req.new_password, Some(&admin_password_hash))
        .await?;
    let new_password_hash = hash_new_password_async(&req.new_password).await?;
    repo::update_password(db, user_id, None, &new_password_hash)
        .await
        .map_err(|e| {
            error!("Failed to update password: {}", e);
            ApiError::internal("更新密码失败".to_string())
        })?;
    if let Err(e) = policy
        .record_password_history(db, user_id, &new_password_hash)
        .await
    {
        warn!("Failed to record password history: {}", e);
    }
    info!(
        "Password changed successfully for user: {}",
        user_row.username
    );
    Ok(serde_json::json!({ "message" : "密码修改成功" }))
}
async fn handle_password_change_failure(
    db: &PgPool,
    redis: &RedisClient,
    policy: &crate::services::PasswordPolicy,
    user_id: uuid::Uuid,
    role: &str,
    sid: &str,
    client_ip: Option<&str>,
) {
    record_credential_verify_failure(redis, "change_password", sid, client_ip).await;
    if role != ROLE_SUPER_ADMIN {
        match repo::record_login_failure_outcome(
            db,
            user_id,
            policy.max_login_attempts,
            i64::from(policy.lockout_duration_minutes),
        )
        .await
        {
            Ok(Some(updated)) if updated.locked_until.is_some_and(|until| until > Utc::now()) => {
                invalidate_admin_subject_state(redis, user_id).await;
            }
            Ok(_) => {}
            Err(e) => {
                error!("Failed to record password change failure for {user_id}: {e}");
            }
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}

async fn hash_new_password_async(password: &str) -> Result<String, ApiError> {
    let owned = password.to_string();
    spawn_blocking_recoverable(move || hash_new_password(&owned))
        .await
        .map_err(|e| ApiError::internal(format!("处理新密码任务异常: {e}")))?
        .map_err(|e| ApiError::internal(format!("处理新密码异常: {e}")))?
}
fn hash_new_password(password: &str) -> Result<String, ApiError> {
    use argon2::{Argon2, PasswordHasher};
    let params = mazbri_auth::argon2_params().map_err(|e| {
        error!("Failed to create Argon2 params: {}", e);
        ApiError::internal("Argon2 参数初始化失败".to_string())
    })?;
    let argon2 = Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    argon2
        .hash_password(password.as_bytes())
        .map_err(|e| {
            error!("Failed to hash password: {}", e);
            ApiError::internal("处理新密码失败".to_string())
        })
        .map(|hash| hash.to_string())
}
