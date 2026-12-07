use super::ConfigState;
use crate::config_center::models::ConfigSearchQuery;
use crate::handlers::helpers::{logged_config_error_response, request_context};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use tracing::info;

pub async fn search_configs(
    State(state): State<ConfigState>,
    headers: HeaderMap,
    Query(query): Query<ConfigSearchQuery>,
) -> Response {
    let request_context = request_context(&headers);
    info!(
        tags = ? query.tags, category = ? query.category, service_name = ? query.service_name,
        request_id = % request_context.request_id, trace_id = % request_context.trace_id,
        "配置搜索请求"
    );
    match state.repo.search_configs(&query).await {
        Ok(page) => {
            info!(
                result_count = page.items.len(),
                total = page.total,
                "配置搜索完成"
            );
            (StatusCode::OK, Json(page)).into_response()
        }
        Err(e) => logged_config_error_response(
            "search_configs",
            mazbri_core::error_codes::INTERNAL_ERROR,
            Some(&request_context.request_id),
            Some(&request_context.trace_id),
            &e,
            Some(false),
            None,
        ),
    }
}
