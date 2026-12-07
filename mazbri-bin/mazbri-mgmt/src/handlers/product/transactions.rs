use crate::handlers::AppState;
use crate::handlers::types::ListParams;
use crate::middleware::auth::{AdminClaims, is_business_admin};
use crate::response::ApiResponse;
use crate::services::product as service;
use axum::{
    Extension,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
pub async fn list_tenant_products(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(code): Path<String>,
    Query(params): Query<ListParams>,
) -> axum::response::Response {
    let tenant_id = match crate::services::tenant::resolve_tenant_id(&state.db, &code).await {
        Ok(uuid) => uuid,
        Err(e) => return e.into_response(),
    };
    let projection = crate::middleware::role_projection::RoleDataProjection::for_claims(&claims);
    service::list_tenant_products(
        &state.product_service,
        tenant_id,
        &code,
        &params,
        is_business_admin(&claims),
        projection,
    )
    .await
}
pub async fn list_tenant_transactions(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Path(code): Path<String>,
    Query(query): Query<super::TransactionListQuery>,
) -> axum::response::Response {
    if !is_business_admin(&claims) {
        return ApiResponse::err(
            StatusCode::FORBIDDEN,
            "只有超级管理员或管理员可以查看交易流水",
        );
    }
    let tenant_id = match crate::services::tenant::resolve_tenant_id(&state.db, &code).await {
        Ok(uuid) => uuid,
        Err(e) => return e.into_response(),
    };
    service::list_tenant_transactions(&state.db, &state.billing_db, tenant_id, &code, &query).await
}
