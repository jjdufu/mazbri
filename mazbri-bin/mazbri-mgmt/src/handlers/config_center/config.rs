use super::{ConfigListParams, CreateConfigRequest, UpdateConfigRequest};
use crate::audit::extract_client_ip;
use crate::error::ApiError;
use crate::handlers::AppState;
use crate::middleware::auth::AdminClaims;
use crate::services::config_center as service;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use mazbri_core::request_context::request_ids;
use std::net::SocketAddr;
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_configs(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(params): Query<ConfigListParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    super::require_config_admin(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let (request_id, trace_id) = request_ids(&headers);
    Ok(Json(
        service::list_configs(&state, client_ip, &request_id, &trace_id, &params).await?,
    ))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_config(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(service_name): Path<String>,
) -> Result<Response, ApiError> {
    super::require_config_admin(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let (request_id, trace_id) = request_ids(&headers);
    service::precheck_config_exists(
        &state,
        &service_name,
        client_ip.clone(),
        &request_id,
        &trace_id,
    )
    .await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Platform,
    )
    .await
    {
        return Ok(*response);
    }
    Ok(
        Json(service::get_config(&state, &service_name, client_ip, &request_id, &trace_id).await?)
            .into_response(),
    )
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_config(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(payload): Json<CreateConfigRequest>,
) -> Result<Response, ApiError> {
    super::require_config_admin(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let (request_id, trace_id) = request_ids(&headers);
    service::precheck_create_config(&state, &payload, client_ip.clone(), &request_id, &trace_id)
        .await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Platform,
    )
    .await
    {
        return Ok(*response);
    }
    let data = service::create_config(&state, &claims, &payload, client_ip, &request_id, &trace_id)
        .await?;
    Ok((StatusCode::CREATED, Json(data)).into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_config(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(service_name): Path<String>,
    Json(payload): Json<UpdateConfigRequest>,
) -> Result<Response, ApiError> {
    super::require_config_admin(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let (request_id, trace_id) = request_ids(&headers);
    service::precheck_update_config(
        &state,
        &service_name,
        &payload,
        client_ip.clone(),
        &request_id,
        &trace_id,
    )
    .await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Platform,
    )
    .await
    {
        return Ok(*response);
    }
    Ok(Json(
        service::update_config(
            &state,
            &claims,
            &service_name,
            &payload,
            client_ip,
            &request_id,
            &trace_id,
        )
        .await?,
    )
    .into_response())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_config(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(service_name): Path<String>,
) -> Result<Response, ApiError> {
    super::require_config_admin(&claims)?;
    let client_ip = extract_client_ip(&headers, Some(addr));
    let (request_id, trace_id) = request_ids(&headers);
    service::precheck_delete_config(
        &state,
        &service_name,
        client_ip.clone(),
        &request_id,
        &trace_id,
    )
    .await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Platform,
    )
    .await
    {
        return Ok(*response);
    }
    Ok(Json(
        service::delete_config(
            &state,
            &claims,
            &service_name,
            client_ip,
            &request_id,
            &trace_id,
        )
        .await?,
    )
    .into_response())
}
