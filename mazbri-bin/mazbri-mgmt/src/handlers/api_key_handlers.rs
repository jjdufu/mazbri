use super::AppState;
use super::types::{CreateApiKeyRequest, UpdateApiKeyRequest};

use crate::audit::extract_client_ip;
use crate::error::ApiError;
use crate::middleware::ClientIp;
use crate::middleware::auth::{AdminClaims, can_manage_tenants, extract_user_id};
use crate::response::{ApiResponse, created};
use crate::services::api_key as svc;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_api_key(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path(code): Path<String>,
    Json(payload): Json<CreateApiKeyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // API 密钥可直接调用网关，签发 / 查看 / 吊销都属于租户敏感操作，与租户管理权限一致。
    if !can_manage_tenants(&claims) {
        return Err(ApiError::Forbidden);
    }
    payload.validate().map_err(ApiError::validation)?;
    svc::precheck_create_api_key(&state.db, &state.auth_db, &code, payload.scopes.as_slice())
        .await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Key,
    )
    .await
    {
        return Ok(*response);
    }
    let user_id = extract_user_id(&claims)?;
    let keyring = crate::services::root_package::ensure_root_material_keyring_for_write_raw(
        &state.cert_http_client,
        &state.cert_service.url,
        &state.cert_service.token,
    )
    .await?;
    let data = svc::create_api_key(svc::CreateApiKeyParams {
        db: &state.db,
        auth_db: &state.auth_db,
        audit: &state.audit,
        keyring: &keyring,
        id_or_code: &code,
        payload: &payload,
        user_id,
        client_ip: Some(client_ip),
    })
    .await?;
    Ok(created(data))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_api_keys(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(code): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    // API 密钥可直接调用网关，签发 / 查看 / 吊销都属于租户敏感操作，与租户管理权限一致。
    if !can_manage_tenants(&claims) {
        return Err(ApiError::Forbidden);
    }
    let data = svc::list_api_keys(
        &state.db,
        &state.auth_db,
        &code,
        can_manage_tenants(&claims),
    )
    .await?;
    Ok(ApiResponse::ok(data))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn revoke_api_key(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path((code, key_prefix)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    // API 密钥可直接调用网关，签发 / 查看 / 吊销都属于租户敏感操作，与租户管理权限一致。
    if !can_manage_tenants(&claims) {
        return Err(ApiError::Forbidden);
    }
    svc::precheck_tenant_api_key(&state.db, &state.auth_db, &code, &key_prefix).await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Key,
    )
    .await
    {
        return Ok(*response);
    }
    let user_id = extract_user_id(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let data = svc::revoke_api_key(svc::RevokeApiKeyParams {
        db: &state.db,
        auth_db: &state.auth_db,
        audit: &state.audit,
        id_or_code: &code,
        key_prefix: &key_prefix,
        user_id,
        username: &claims.sub,
        client_ip,
    })
    .await?;
    Ok(ApiResponse::ok(data).into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_api_key(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path((code, key_prefix)): Path<(String, String)>,
    Json(payload): Json<UpdateApiKeyRequest>,
) -> Result<axum::response::Response, ApiError> {
    // 续期 API 密钥属于租户写操作，与租户管理权限一致。
    if !can_manage_tenants(&claims) {
        return Err(ApiError::Forbidden);
    }
    payload.validate().map_err(ApiError::validation)?;
    svc::precheck_tenant_api_key(&state.db, &state.auth_db, &code, &key_prefix).await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Key,
    )
    .await
    {
        return Ok(*response);
    }
    let user_id = extract_user_id(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let data = svc::update_api_key(svc::UpdateApiKeyParams {
        db: &state.db,
        auth_db: &state.auth_db,
        audit: &state.audit,
        id_or_code: &code,
        key_prefix: &key_prefix,
        payload: &payload,
        user_id,
        client_ip,
    })
    .await?;
    Ok(ApiResponse::ok(data).into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn rotate_api_key(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    Path((code, key_prefix)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    // 轮换 API 密钥会立即吊销旧密钥并签发明文新密钥，与租户管理权限一致。
    if !can_manage_tenants(&claims) {
        return Err(ApiError::Forbidden);
    }
    svc::precheck_tenant_api_key(&state.db, &state.auth_db, &code, &key_prefix).await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Key,
    )
    .await
    {
        return Ok(*response);
    }
    let user_id = extract_user_id(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let keyring = crate::services::root_package::ensure_root_material_keyring_for_write_raw(
        &state.cert_http_client,
        &state.cert_service.url,
        &state.cert_service.token,
    )
    .await?;
    let data = svc::rotate_api_key(svc::RotateApiKeyParams {
        db: &state.db,
        auth_db: &state.auth_db,
        audit: &state.audit,
        keyring: &keyring,
        id_or_code: &code,
        key_prefix: &key_prefix,
        user_id,
        username: &claims.sub,
        client_ip,
    })
    .await?;
    Ok(ApiResponse::ok(data).into_response())
}
