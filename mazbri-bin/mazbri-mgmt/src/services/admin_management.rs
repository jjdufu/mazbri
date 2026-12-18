mod helpers;
use crate::audit::{AuditAction, AuditLogRequest, AuditResourceType, AuditService};
use crate::error::ApiError;
use crate::handlers::types::{
    AdminListParams, CreateAdminRequest, ResetPasswordRequest, SetAdminStatusRequest,
    UpdateAdminRequest,
};
use crate::middleware::auth::{AdminClaims, ROLE_SUPER_ADMIN, can_manage_admins};
use crate::repositories::admin_management as repo;
use crate::services::PasswordPolicyCache;
use sqlx::PgPool;
use tracing::{info, warn};
fn admin_row_to_public_json(row: &repo::AdminRow) -> serde_json::Value {
    serde_json::json!(
        { "id" : row.id, "username" : row.username, "display_name" : row.display_name,
        "email" : row.email, "role" : row.role, "is_active" : row.is_active,
        "password_changed_at" : row.password_changed_at, "force_password_reset" : row
        .force_password_reset, "mfa_enabled" : row.mfa.mfa_enabled, "mfa_required" : row.mfa.mfa_required, "created_at" : row.created_at, "updated_at" : row.updated_at,
        "last_login_at" : row.last_login_at, }
    )
}
fn admin_row_to_detail_json(row: &repo::AdminRow) -> serde_json::Value {
    serde_json::json!(
        { "id" : row.id, "username" : row.username, "display_name" : row.display_name,
        "email" : row.email, "role" : row.role, "is_active" : row.is_active,
        "password_changed_at" : row.password_changed_at, "force_password_reset" : row
        .force_password_reset, "mfa_enabled" : row.mfa.mfa_enabled, "mfa_required" : row.mfa.mfa_required,
        "payload_access_enabled" : row.payload_access_enabled, "created_at" : row.created_at,
        "updated_at" : row.updated_at, "last_login_at" : row.last_login_at, }
    )
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_admins(
    pool: &PgPool,
    claims: &AdminClaims,
    params: &AdminListParams,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let page = params.page.max(1);
    let page_size = params.page_size.clamp(1, helpers::MAX_PAGE_SIZE);
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let search_pattern = params
        .q
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(mazbri_core::config::contains_ilike_pattern);
    let search_ref = search_pattern.as_deref();
    let filters = crate::list_query::parse_and_validate_filters(
        params.filters.as_deref(),
        &crate::list_query::admins_catalog(),
    )
    .map_err(|e| ApiError::validation(e.message))?;
    let total = repo::count_admins(
        pool,
        params.role.as_deref(),
        params.status.as_deref(),
        search_ref,
        &filters,
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to count admins: {}", e);
        ApiError::internal("统计管理员数量失败".to_string())
    })?;
    let rows = repo::list_admins(
        pool,
        params.role.as_deref(),
        params.status.as_deref(),
        search_ref,
        &filters,
        i64::from(page_size),
        offset,
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to list admins: {}", e);
        ApiError::internal("获取管理员列表失败".to_string())
    })?;
    let items: Vec<serde_json::Value> = rows.iter().map(admin_row_to_public_json).collect();
    let total_pages = mazbri_core::num::f64_to_u64(
        (mazbri_core::num::i64_to_f64(total) / f64::from(page_size)).ceil(),
    );
    Ok(serde_json::json!(
        { "items" : items, "total" : total, "page" : page, "page_size" : page_size,
        "total_pages" : total_pages, }
    ))
}
/// # Errors
///
/// 无权限、角色不合法、密码策略不符或用户名已存在时返回错误。
pub async fn precheck_create_admin(
    pool: &PgPool,
    password_policy_cache: &PasswordPolicyCache,
    claims: &AdminClaims,
    req: &CreateAdminRequest,
) -> Result<(), ApiError> {
    helpers::validate_manage_admins(claims)?;
    helpers::validate_assignable_role(claims, &req.role)?;
    helpers::validate_password_strength(password_policy_cache, &req.password).await?;
    if req.username.is_empty() || req.username.len() > 100 {
        return Err(ApiError::validation(
            "用户名必须是 1-100 个字符".to_string(),
        ));
    }
    let exists = repo::username_exists(pool, &req.username)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to check username existence: {e}")))?;
    if exists {
        info!("Username already exists: {}", req.username);
        return Err(ApiError::validation("用户名已存在".to_string()));
    }
    Ok(())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_admin(
    pool: &PgPool,
    audit: &AuditService,
    password_policy_cache: &PasswordPolicyCache,
    claims: &AdminClaims,
    req: &CreateAdminRequest,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    precheck_create_admin(pool, password_policy_cache, claims, req).await?;
    let password_hash = helpers::hash_password_async(&req.password)
        .await
        .map_err(|e| {
            tracing::error!("Failed to hash password: {}", e);
            ApiError::internal("处理密码失败".to_string())
        })?;
    let effective_payload_access =
        claims.role == ROLE_SUPER_ADMIN && req.mfa_required && req.payload_access_enabled;
    let row = repo::insert_admin(
        pool,
        repo::InsertAdminParams {
            username: &req.username,
            display_name: &req.display_name,
            email: req.email.as_deref(),
            password_hash: &password_hash,
            role: &req.role,
            force_password_reset: req.force_password_reset,
            mfa_required: req.mfa_required,
            payload_access_enabled: effective_payload_access,
        },
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to create admin: {}", e);
        ApiError::internal("创建管理员失败".to_string())
    })?;
    let policy = password_policy_cache.get().await;
    if let Err(e) = policy
        .record_password_history(pool, row.id, &password_hash)
        .await
    {
        warn!("Failed to record password history: {}", e);
    }
    info!(
        "Admin created: {} (role: {}) by {}",
        row.username, row.role, claims.sub
    );
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminCreate,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(row.id.to_string()),
        details: Some(serde_json::json!({
            "username": row.username,
            "role": row.role,
            "mfa_required": row.mfa.mfa_required,
        })),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(admin_row_to_public_json(&row))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_admin(
    pool: &PgPool,
    claims: &AdminClaims,
    id: uuid::Uuid,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let row = repo::find_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to get admin: {}", e);
            ApiError::internal("获取管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    Ok(admin_row_to_detail_json(&row))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
/// 只判断这次保存是否要把 `mfa_required` 从 true 改为 false。校验失败时与更新接口相同。
///
/// # Errors
///
/// 无权限、目标不存在或目标是超级管理员时返回错误。
pub async fn admin_update_lifts_mfa_requirement(
    pool: &PgPool,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &UpdateAdminRequest,
) -> Result<bool, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let has_updates = req.display_name.is_some()
        || req.email.is_some()
        || req.role.is_some()
        || req.mfa_required.is_some()
        || req.force_password_reset.is_some()
        || req.payload_access_enabled.is_some();
    if !has_updates {
        return Err(ApiError::validation("没有要更新的字段".to_string()));
    }
    let current = repo::find_edit_state(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to load admin edit state: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    if req.role.as_ref().is_some_and(|role| role != &current.role)
        || req.force_password_reset.is_some()
        || req.mfa_required.is_some()
        || req.payload_access_enabled.is_some()
    {
        helpers::ensure_not_super_admin_target(&current.role)?;
    }
    if let Some(role) = req.role.as_deref()
        && role != current.role
    {
        helpers::validate_assignable_role(claims, role)?;
    }
    Ok(current.mfa_required && req.mfa_required == Some(false))
}

/// 这次编辑是否会递增 `auth_epoch`。未变化的标记和已经为 true 的强制改密不加。
#[must_use]
pub fn auth_epoch_should_bump(current: &repo::AdminEditState, req: &UpdateAdminRequest) -> bool {
    let role_changed = req.role.as_deref().is_some_and(|role| role != current.role);
    let mfa_required_changed = req
        .mfa_required
        .is_some_and(|value| value != current.mfa_required);
    let force_reset_raised =
        req.force_password_reset == Some(true) && !current.force_password_reset;
    let effective_mfa_required = req.mfa_required.unwrap_or(current.mfa_required);
    let next_payload_access = if effective_mfa_required {
        req.payload_access_enabled
            .unwrap_or(current.payload_access_enabled)
    } else {
        false
    };
    let payload_access_changed = next_payload_access != current.payload_access_enabled;
    role_changed || mfa_required_changed || force_reset_raised || payload_access_changed
}

/// 收敛 `payload_access_enabled` 更新值：若有效 `mfa_required` 为 `false`，同步清零。
#[must_use]
pub fn resolve_update_payload_access(
    current: &repo::AdminEditState,
    req: &UpdateAdminRequest,
) -> Option<bool> {
    let effective_mfa_required = req.mfa_required.unwrap_or(current.mfa_required);
    if effective_mfa_required {
        req.payload_access_enabled
    } else if current.payload_access_enabled || req.payload_access_enabled == Some(true) {
        Some(false)
    } else {
        req.payload_access_enabled
    }
}

/// 构造 `update_admin` 审计 `details`：严禁泄露 `payload_access_enabled` 或仅因隐藏权限翻转导致的 `auth_epoch_bumped`。
#[must_use]
pub fn build_update_audit_details(
    username: &str,
    req: &UpdateAdminRequest,
    bump_epoch: bool,
) -> serde_json::Value {
    let non_hidden_requested = req.display_name.is_some()
        || req.email.is_some()
        || req.role.is_some()
        || req.mfa_required.is_some()
        || req.force_password_reset.is_some();
    let mut details = serde_json::Map::new();
    details.insert("username".to_string(), serde_json::json!(username));
    if non_hidden_requested {
        details.insert(
            "auth_epoch_bumped".to_string(),
            serde_json::json!(bump_epoch),
        );
    }
    details.insert(
        "updated_fields".to_string(),
        serde_json::json!({
            "display_name": req.display_name.is_some(),
            "email": req.email.is_some(),
            "role": req.role.is_some(),
            "mfa_required": req.mfa_required.is_some(),
            "force_password_reset": req.force_password_reset.is_some(),
        }),
    );
    serde_json::Value::Object(details)
}

/// 这次编辑是否会递增安全吊销代 `revoked_epoch`（仅强制改密抬升为 true 时吊销刷新令牌；仅改角色或 `mfa_required` 不递增）。
#[must_use]
pub fn revoked_epoch_should_bump(
    current_force_password_reset: bool,
    requested_force_password_reset: Option<bool>,
) -> bool {
    requested_force_password_reset == Some(true) && !current_force_password_reset
}

/// # Errors
///
/// 无权限、校验失败或数据库更新失败时返回错误。
pub async fn update_admin(
    pool: &PgPool,
    audit: &AuditService,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &UpdateAdminRequest,
    client_ip: Option<String>,
    fresh_for_lift: bool,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let current = repo::find_role_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    // 超级管理员：只允许修改显示名 / 邮箱；角色与强制改密等安全属性不可经由账号管理修改。
    if req.role.as_ref().is_some_and(|role| role != &current.role)
        || req.force_password_reset.is_some()
        || req.mfa_required.is_some()
        || req.payload_access_enabled.is_some()
    {
        helpers::ensure_not_super_admin_target(&current.role)?;
    }
    if let Some(ref role) = req.role
        && role != &current.role
    {
        helpers::validate_assignable_role(claims, role)?;
    }
    let has_updates = req.display_name.is_some()
        || req.email.is_some()
        || req.role.is_some()
        || req.mfa_required.is_some()
        || req.force_password_reset.is_some()
        || req.payload_access_enabled.is_some();
    if !has_updates {
        return Err(ApiError::validation("没有要更新的字段".to_string()));
    }
    let current_flags = repo::find_edit_state(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to load admin edit state: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    let bump_epoch = auth_epoch_should_bump(&current_flags, req);
    let bump_revoked_epoch =
        revoked_epoch_should_bump(current_flags.force_password_reset, req.force_password_reset);
    let lifts_mfa_requirement = current_flags.mfa_required && req.mfa_required == Some(false);
    if lifts_mfa_requirement && !fresh_for_lift {
        return Err(ApiError::validation(
            "解除强制 MFA 需要重新验证".to_string(),
        ));
    }
    let payload_access_enabled = resolve_update_payload_access(&current_flags, req);
    let row = repo::update_admin(
        pool,
        repo::AdminUpdate {
            id,
            display_name: req.display_name.as_deref(),
            email: req.email.as_deref(),
            role: req.role.as_deref(),
            mfa_required: req.mfa_required,
            force_password_reset: req.force_password_reset,
            payload_access_enabled,
            bump_epoch,
            bump_revoked_epoch,
        },
    )
    .await
    .map_err(|e| {
        tracing::error!("Failed to update admin: {}", e);
        ApiError::internal("更新管理员失败".to_string())
    })?;
    info!("Admin updated: {} by {}", current.username, claims.sub);
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminUpdate,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(id.to_string()),
        details: Some(build_update_audit_details(
            &current.username,
            req,
            bump_epoch,
        )),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(admin_row_to_detail_json(&row))
}
/// # Errors
///
/// 无权限、自删除或目标不存在/受保护时返回错误。
pub async fn precheck_delete_admin(
    pool: &PgPool,
    claims: &AdminClaims,
    id: uuid::Uuid,
) -> Result<(), ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    if claims.user_id == id.to_string() {
        return Err(ApiError::validation("不能删除自己的账户".to_string()));
    }
    let current = repo::find_role_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&current.role)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_admin(
    pool: &PgPool,
    audit: &AuditService,
    claims: &AdminClaims,
    id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    if claims.user_id == id.to_string() {
        return Err(ApiError::validation("不能删除自己的账户".to_string()));
    }
    let current = repo::find_role_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&current.role)?;
    repo::delete_admin(pool, id).await.map_err(|e| {
        tracing::error!("Failed to delete admin: {}", e);
        ApiError::internal("删除管理员失败".to_string())
    })?;
    info!("Admin deleted: {} by {}", current.username, claims.sub);
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminDelete,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(id.to_string()),
        details: Some(serde_json::json!(
            { "username" : current.username, "role" : current.role, }
        )),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(serde_json::json!({ "message" : "管理员已删除" }))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
/// 重置密码预检通过后产出的上下文。
pub struct PasswordResetPrecheck {
    admin: repo::AdminBriefRow,
    policy: crate::services::PasswordPolicy,
}

/// 重置密码的校验。通过后调用方再消费 fresh，失败不会消耗授权。
///
/// # Errors
///
/// 权限、复杂度、目标保护或历史密码校验失败时返回错误。
pub async fn precheck_password_reset(
    pool: &PgPool,
    password_policy_cache: &PasswordPolicyCache,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &ResetPasswordRequest,
) -> Result<PasswordResetPrecheck, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    helpers::validate_password_strength(password_policy_cache, &req.new_password).await?;
    let admin = repo::find_brief_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&admin.role)?;
    let policy = password_policy_cache.get().await;
    policy
        .check_password_reuse(pool, id, &req.new_password, Some(&admin.password_hash))
        .await?;
    Ok(PasswordResetPrecheck { admin, policy })
}

/// 重置 MFA 前的目标校验。未启用时不算失败，调用方不应再要 fresh。
///
/// # Errors
///
/// 无权限、目标不存在或目标是超级管理员时返回错误。
pub async fn precheck_mfa_reset(
    pool: &PgPool,
    claims: &AdminClaims,
    id: uuid::Uuid,
) -> Result<(), ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let admin = repo::find_mfa_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&admin.role)?;
    if !admin.mfa_enabled {
        return Err(ApiError::validation("该用户未启用 MFA".to_string()));
    }
    Ok(())
}

/// # Errors
///
/// 无权限、校验失败或数据库更新失败时返回错误。
pub async fn reset_password(
    pool: &PgPool,
    audit: &AuditService,
    precheck: PasswordResetPrecheck,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &ResetPasswordRequest,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let PasswordResetPrecheck { admin, policy } = precheck;
    helpers::ensure_not_super_admin_target(&admin.role)?;
    let password_hash = helpers::hash_password_async(&req.new_password)
        .await
        .map_err(|e| {
            tracing::error!("Failed to hash password: {}", e);
            ApiError::internal("处理密码失败".to_string())
        })?;
    let effective_force_reset =
        repo::update_password(pool, id, &password_hash, req.force_password_reset)
            .await
            .map_err(|e| {
                tracing::error!("Failed to update password: {}", e);
                ApiError::internal("更新密码失败".to_string())
            })?;
    if let Err(e) = policy
        .record_password_history(pool, id, &password_hash)
        .await
    {
        warn!("Failed to record password history: {}", e);
    }
    info!(
        "Password reset for admin: {} by {}",
        admin.username, claims.sub
    );
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminPasswordReset,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(id.to_string()),
        details: Some(serde_json::json!({
            "username": admin.username,
            "force_password_reset": effective_force_reset,
            "auth_epoch_bumped": true,
        })),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(serde_json::json!({ "message" : "密码已重置" }))
}
/// # Errors
///
/// 无权限、自禁用或目标不存在/受保护时返回错误。
pub async fn precheck_set_status(
    pool: &PgPool,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &SetAdminStatusRequest,
) -> Result<(), ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    if claims.user_id == id.to_string() && !req.is_active {
        return Err(ApiError::validation("不能禁用自己的账户".to_string()));
    }
    let admin = repo::find_status_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&admin.role)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn set_status(
    pool: &PgPool,
    audit: &AuditService,
    claims: &AdminClaims,
    id: uuid::Uuid,
    req: &SetAdminStatusRequest,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    if claims.user_id == id.to_string() && !req.is_active {
        return Err(ApiError::validation("不能禁用自己的账户".to_string()));
    }
    let admin = repo::find_status_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&admin.role)?;
    if admin.is_active == req.is_active {
        return Ok(serde_json::json!({ "message" : "状态未变化" }));
    }
    repo::update_status(pool, id, req.is_active)
        .await
        .map_err(|e| {
            tracing::error!("Failed to update status: {}", e);
            ApiError::internal("更新状态失败".to_string())
        })?;
    let status_text = if req.is_active { "enabled" } else { "disabled" };
    info!(
        "Admin {}: {} by {}",
        status_text, admin.username, claims.sub
    );
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminStatusChange,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(id.to_string()),
        details: Some(serde_json::json!({
            "username": admin.username,
            "auth_epoch_bumped": true,
        })),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(serde_json::json!(
        { "message" : if req.is_active { "管理员已启用" } else {
        "管理员已禁用" } }
    ))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn reset_mfa(
    pool: &PgPool,
    audit: &AuditService,
    claims: &AdminClaims,
    id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    if !can_manage_admins(claims) {
        return Err(ApiError::Forbidden);
    }
    let admin = repo::find_mfa_by_id(pool, id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to check admin: {}", e);
            ApiError::internal("检查管理员失败".to_string())
        })?
        .ok_or_else(|| ApiError::not_found("admin".to_string(), id.to_string()))?;
    helpers::ensure_not_super_admin_target(&admin.role)?;
    if !admin.mfa_enabled {
        return Ok(serde_json::json!({ "message" : "该用户未启用 MFA" }));
    }
    repo::reset_mfa(pool, id).await.map_err(|e| {
        tracing::error!("Failed to reset MFA: {}", e);
        ApiError::internal("重置 MFA 失败".to_string())
    })?;
    info!("MFA reset for admin: {} by {}", admin.username, claims.sub);
    let audit_user_id = helpers::extract_audit_user_id(claims)?;
    audit.log(AuditLogRequest {
        user_id: Some(audit_user_id),
        action: AuditAction::AdminMfaReset,
        resource_type: AuditResourceType::Admin,
        resource_id: Some(id.to_string()),
        details: Some(serde_json::json!({
            "username": admin.username,
            "action": "mfa_reset",
            "auth_epoch_bumped": true,
        })),
        ip_address: client_ip,
        ..Default::default()
    });
    Ok(serde_json::json!({ "message" : "MFA 已重置" }))
}

#[cfg(test)]
mod epoch_bump_tests {
    use super::{
        admin_row_to_detail_json, admin_row_to_public_json, auth_epoch_should_bump,
        build_update_audit_details, resolve_update_payload_access,
    };
    use crate::handlers::types::UpdateAdminRequest;
    use crate::repositories::admin::AdminMfaFlags;
    use crate::repositories::admin_management::{AdminEditState, AdminRow};
    use chrono::Utc;

    fn edit_state(
        role: &str,
        mfa_required: bool,
        force_password_reset: bool,
        payload_access_enabled: bool,
    ) -> AdminEditState {
        AdminEditState {
            id: uuid::Uuid::nil(),
            username: "alice".to_string(),
            role: role.to_string(),
            mfa_required,
            force_password_reset,
            payload_access_enabled,
        }
    }

    fn update_req() -> UpdateAdminRequest {
        UpdateAdminRequest {
            display_name: None,
            email: None,
            role: None,
            mfa_required: None,
            force_password_reset: None,
            payload_access_enabled: None,
        }
    }

    #[test]
    fn unchanged_mfa_required_does_not_bump() {
        let mut req = update_req();
        req.mfa_required = Some(true);
        assert!(!auth_epoch_should_bump(
            &edit_state("R_FINANCE", true, false, false),
            &req
        ));
    }

    #[test]
    fn force_reset_already_true_does_not_bump() {
        let mut req = update_req();
        req.force_password_reset = Some(true);
        assert!(!auth_epoch_should_bump(
            &edit_state("R_FINANCE", false, true, false),
            &req
        ));
    }

    #[test]
    fn email_only_does_not_bump() {
        assert!(!auth_epoch_should_bump(
            &edit_state("R_FINANCE", false, false, false),
            &update_req()
        ));
    }

    #[test]
    fn raising_force_reset_or_changing_role_bumps() {
        let mut force_req = update_req();
        force_req.force_password_reset = Some(true);
        assert!(auth_epoch_should_bump(
            &edit_state("R_FINANCE", false, false, false),
            &force_req
        ));
        let mut role_req = update_req();
        role_req.role = Some("R_VIEWER".to_string());
        assert!(auth_epoch_should_bump(
            &edit_state("R_FINANCE", false, false, false),
            &role_req
        ));
    }

    #[test]
    fn payload_access_flip_bumps_epoch_and_lifting_mfa_clears_payload_access() {
        let mut grant_req = update_req();
        grant_req.payload_access_enabled = Some(true);
        let state = edit_state("R_FINANCE", true, false, false);
        assert!(auth_epoch_should_bump(&state, &grant_req));

        let same_state = edit_state("R_FINANCE", true, false, true);
        assert!(!auth_epoch_should_bump(&same_state, &grant_req));

        let mut lift_mfa_req = update_req();
        lift_mfa_req.mfa_required = Some(false);
        assert!(auth_epoch_should_bump(&same_state, &lift_mfa_req));
        assert_eq!(
            resolve_update_payload_access(&same_state, &lift_mfa_req),
            Some(false)
        );
    }

    #[test]
    fn public_view_and_audit_details_never_leak_payload_access() {
        let now = Utc::now();
        let row = AdminRow {
            id: uuid::Uuid::nil(),
            username: "alice".to_string(),
            display_name: "Alice".to_string(),
            email: None,
            role: "R_FINANCE".to_string(),
            is_active: true,
            password_changed_at: now,
            force_password_reset: false,
            mfa: AdminMfaFlags {
                mfa_enabled: true,
                mfa_required: true,
            },
            payload_access_enabled: true,
            created_at: now,
            updated_at: now,
            last_login_at: None,
        };
        let pub_json = admin_row_to_public_json(&row);
        assert!(pub_json.get("payload_access_enabled").is_none());
        let detail_json = admin_row_to_detail_json(&row);
        assert_eq!(
            detail_json["payload_access_enabled"],
            serde_json::json!(true)
        );

        let mut hidden_only = update_req();
        hidden_only.payload_access_enabled = Some(true);
        let hidden_details = build_update_audit_details("alice", &hidden_only, true);
        let text = hidden_details.to_string();
        assert!(!text.contains("payload_access_enabled"));
        assert!(hidden_details.get("auth_epoch_bumped").is_none());

        let mut visible = update_req();
        visible.display_name = Some("Alice 2".to_string());
        visible.payload_access_enabled = Some(true);
        let visible_details = build_update_audit_details("alice", &visible, true);
        assert_eq!(
            visible_details["auth_epoch_bumped"],
            serde_json::json!(true)
        );
        assert!(
            !visible_details
                .to_string()
                .contains("payload_access_enabled")
        );
    }
}
