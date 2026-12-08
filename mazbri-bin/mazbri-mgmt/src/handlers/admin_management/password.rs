use crate::audit::extract_client_ip;
use crate::error::ApiError;
use crate::handlers::state::AppState;
use crate::handlers::types::ResetPasswordRequest;
use crate::middleware::auth::AdminClaims;
use crate::response::ApiResponse;
use crate::services::admin_management as svc;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, State},
    response::IntoResponse,
};
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn reset_admin_password(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Json(req): Json<ResetPasswordRequest>,
) -> Result<axum::response::Response, ApiError> {
    let precheck = match svc::precheck_password_reset(
        &state.admin_db,
        &state.password_policy_cache,
        &claims,
        id,
        &req,
    )
    .await
    {
        Ok(precheck) => precheck,
        Err(error) => return Ok(error.into_response()),
    };
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Admin,
    )
    .await
    {
        return Ok(*response);
    }
    let client_ip = extract_client_ip(&headers, Some(addr));
    let data = svc::reset_password(
        &state.admin_db,
        &state.audit,
        precheck,
        &claims,
        id,
        &req,
        client_ip,
    )
    .await?;
    crate::middleware::auth::invalidate_admin_subject_state(&state.redis, id).await;
    Ok(ApiResponse::ok(data).into_response())
}
