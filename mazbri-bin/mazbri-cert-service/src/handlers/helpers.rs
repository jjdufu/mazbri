use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mazbri_core::error_codes;
pub use mazbri_core::request_context::request_context;
use std::fmt::Display;
use tracing::{error, warn};
const NOT_FOUND_MESSAGE: &str = "资源未找到";
const VALIDATION_ERROR_MESSAGE: &str = "请求参数校验失败";
const INTERNAL_SERVER_ERROR_MESSAGE: &str = "内部服务器错误";
fn severity_for_error_code(code: &str) -> &'static str {
    match code {
        error_codes::NOT_FOUND | error_codes::VALIDATION_ERROR => "warn",
        _ => "error",
    }
}
fn status_for_error_code(code: &str) -> StatusCode {
    match code {
        error_codes::NOT_FOUND => StatusCode::NOT_FOUND,
        error_codes::VALIDATION_ERROR => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
fn controlled_message(code: &str) -> &'static str {
    match code {
        error_codes::NOT_FOUND => NOT_FOUND_MESSAGE,
        error_codes::VALIDATION_ERROR => VALIDATION_ERROR_MESSAGE,
        _ => INTERNAL_SERVER_ERROR_MESSAGE,
    }
}
fn config_error_response_body(
    error_code: &str,
    message: String,
    success: Option<bool>,
) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    if let Some(success) = success {
        body.insert("success".to_string(), serde_json::Value::Bool(success));
    }
    body.insert(
        "error".to_string(),
        serde_json::Value::String(String::from(error_code)),
    );
    body.insert("message".to_string(), serde_json::Value::String(message));
    serde_json::Value::Object(body)
}
fn resolve_trace_context(request_id: Option<&str>, trace_id: Option<&str>) -> (String, String) {
    let context = mazbri_core::request_context::request_context_values(request_id, trace_id);
    (context.request_id, context.trace_id)
}
#[must_use]
pub fn controlled_config_error_response(
    error_code: &str,
    success: Option<bool>,
    message: Option<String>,
) -> Response {
    let message = message.unwrap_or_else(|| controlled_message(error_code).to_string());
    (
        status_for_error_code(error_code),
        Json(config_error_response_body(error_code, message, success)),
    )
        .into_response()
}
pub fn logged_config_error_response(
    action: &str,
    error_code: &str,
    request_id: Option<&str>,
    trace_id: Option<&str>,
    err: &dyn Display,
    success: Option<bool>,
    message: Option<String>,
) -> Response {
    let (request_id, trace_id) = resolve_trace_context(request_id, trace_id);
    let severity = severity_for_error_code(error_code);
    match severity {
        "warn" => {
            warn!(
                service = mazbri_core::ServiceName::Cert.as_str(), event = "config_handler_failed",
                severity = severity, error_code = error_code, request_id = request_id,
                trace_id = trace_id, action = action, error = % err, "{} failed", action
            );
        }
        _ => {
            error!(
                service = mazbri_core::ServiceName::Cert.as_str(), event = "config_handler_failed",
                severity = severity, error_code = error_code, request_id = request_id,
                trace_id = trace_id, action = action, error = % err, "{} failed", action
            );
        }
    }
    controlled_config_error_response(error_code, success, message)
}
