use super::{AppState, HandlerError};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mazbri_analytics::clickhouse::billing_charges::{
    BillingChargesByRequestIdsRequest, BillingChargesProductSummaryRequest,
};
use mazbri_analytics::error::AnalyticsError;
use tracing::{error, warn};

fn bad_request(error: &str, message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(HandlerError {
            error: error.to_string(),
            message,
        }),
    )
        .into_response()
}

fn map_ch_error(err: &AnalyticsError, context: &str) -> Response {
    match err {
        AnalyticsError::Config(msg) => bad_request("invalid_params", msg.clone()),
        AnalyticsError::QueryTimeout(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(HandlerError {
                error: "query_timeout".to_string(),
                message: "查询超时，请缩小时间范围后重试".to_string(),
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
        other => {
            error!(error = %other, "{context} 失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(HandlerError {
                    error: "query_failed".to_string(),
                    message: format!("{context} 失败"),
                }),
            )
                .into_response()
        }
    }
}

/// `POST /api/v1/billing-charges/by-request-ids`：按 `request_ids` 批量反查 CH `billing_charges`
/// 实扣凭证，并对未命中请求回查 `request_logs` 解析 `event_id` 供上层点查 PG 去重窄表。
pub async fn query_billing_charges_by_request_ids(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: BillingChargesByRequestIdsRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "billing-charges/by-request-ids 请求体无效");
            return bad_request("invalid_request", e.to_string());
        }
    };
    match state
        .clickhouse_client
        .query_billing_charges_by_request_ids(&req)
        .await
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => map_ch_error(&e, "查询实扣凭证"),
    }
}

/// `POST /api/v1/billing-charges/product-summary`：按产品汇总 `billing_charges FINAL` 正额实扣，
/// 供日对账按产品金额独立核对（入口强制校验 `billing_charges_ttl_days` 下界）。
pub async fn query_billing_charges_product_summary(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: BillingChargesProductSummaryRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "billing-charges/product-summary 请求体无效");
            return bad_request("invalid_request", e.to_string());
        }
    };
    let now_unix = chrono::Utc::now().timestamp();
    match state
        .clickhouse_client
        .query_billing_charges_product_summary(&req, now_unix)
        .await
    {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => map_ch_error(&e, "查询按产品实扣汇总"),
    }
}
