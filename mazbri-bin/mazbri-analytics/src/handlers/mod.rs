mod billing_charges;
mod call_search;
mod health;
mod metrics;
mod olap;
mod request;
mod request_analytics;
mod slo;
mod time;
mod topology;
mod traces;
#[derive(Debug, serde::Serialize)]
pub(crate) struct HandlerError {
    pub error: String,
    pub message: String,
}

pub(crate) fn analytics_error_response(
    e: &mazbri_analytics::error::AnalyticsError,
) -> axum::response::Response {
    use axum::{Json, http::StatusCode, response::IntoResponse};
    use mazbri_analytics::error::AnalyticsError;
    match e {
        AnalyticsError::Core(mazbri_core::CoreError::Validation(msg))
        | AnalyticsError::Config(msg) => (
            StatusCode::BAD_REQUEST,
            Json(HandlerError {
                error: "invalid_params".to_string(),
                message: msg.clone(),
            }),
        )
            .into_response(),
        AnalyticsError::TooManyRequests(_) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(HandlerError {
                error: "too_many_requests".to_string(),
                message: "并发明细查询过多，请稍后重试".to_string(),
            }),
        )
            .into_response(),
        AnalyticsError::QueryTimeout(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(HandlerError {
                error: "query_timeout".to_string(),
                message: "查询超时，请缩小时间范围后重试".to_string(),
            }),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(HandlerError {
                error: "query_failed".to_string(),
                message: "查询失败".to_string(),
            }),
        )
            .into_response(),
    }
}
pub use billing_charges::{
    query_billing_charges_by_request_ids, query_billing_charges_product_summary,
};
pub use call_search::{request_histogram, request_stages};
pub use health::AppState;
pub use health::health_check;
pub use metrics::{
    get_metric_timeseries, get_metrics_catalog, get_metrics_overview, get_services_health,
};
pub use olap::{get_active_products, olap_query};
pub use request::{lookup_request_payload_index, query_request_logs};
pub use request_analytics::{get_upstream_billing_summary, get_upstream_hourly_billing};
pub use slo::get_slo_status;
pub use time::parse_time_string;
pub use topology::get_topology;
pub use traces::{get_trace, list_trace_services, search_traces};
