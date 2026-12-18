use crate::greptimedb::SanitizationError;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mazbri_core::{CoreError, ErrorResponse, core_error_response_match, error_codes};
use thiserror::Error;
#[derive(Debug, Error)]
pub enum AnalyticsError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("GreptimeDB 错误: {0}")]
    GreptimeDB(String),
    #[error("ClickHouse 错误: {0}")]
    ClickHouse(String),
    #[error("查询超时: {0}")]
    QueryTimeout(String),
    #[error("请求过于频繁: {0}")]
    TooManyRequests(String),
    #[error("配置错误: {0}")]
    Config(String),
    #[error("HTTP 请求失败: {0}")]
    Http(#[from] reqwest::Error),
}
pub type Result<T> = std::result::Result<T, AnalyticsError>;

impl AnalyticsError {
    /// 从 `moka` 缓存返回的 `Arc<AnalyticsError>` 还原同类错误变体，保留超时、限流与参数校验语义。
    #[must_use]
    pub fn from_cached(err: &std::sync::Arc<Self>) -> Self {
        match err.as_ref() {
            Self::Core(CoreError::Validation(msg)) => {
                Self::Core(CoreError::Validation(msg.clone()))
            }
            Self::Core(CoreError::Config(msg)) | Self::Config(msg) => Self::Config(msg.clone()),
            Self::Core(other) => Self::Core(CoreError::Internal(other.to_string())),
            Self::GreptimeDB(msg) => Self::GreptimeDB(msg.clone()),
            Self::ClickHouse(msg) => Self::ClickHouse(msg.clone()),
            Self::QueryTimeout(msg) => Self::QueryTimeout(msg.clone()),
            Self::TooManyRequests(msg) => Self::TooManyRequests(msg.clone()),
            Self::Http(err) if err.is_timeout() => Self::QueryTimeout(err.to_string()),
            Self::Http(err) => Self::GreptimeDB(err.to_string()),
        }
    }
}
impl ErrorResponse for AnalyticsError {
    fn status_code(&self) -> StatusCode {
        core_error_response_match!(self, status_code, {
            Self::QueryTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::GreptimeDB(_) | Self::ClickHouse(_) | Self::Config(_) | Self::Http(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })
    }
    fn error_code(&self) -> &'static str {
        core_error_response_match!(self, error_code, {
            Self::QueryTimeout(_) => "QUERY_TIMEOUT",
            Self::TooManyRequests(_) => "TOO_MANY_REQUESTS",
            Self::GreptimeDB(_) | Self::ClickHouse(_) => error_codes::DATABASE_ERROR,
            Self::Config(_) => error_codes::CONFIG_ERROR,
            Self::Http(_) => error_codes::NETWORK_ERROR,
        })
    }
    fn detail(&self) -> Option<String> {
        core_error_response_match!(self, detail, {
            _ => Some(self.to_string()),
        })
    }
    fn safe_message(&self) -> String {
        core_error_response_match!(self, safe_message, {
            Self::QueryTimeout(_) => "查询超时，请缩小时间范围后重试".to_string(),
            Self::TooManyRequests(_) => "并发明细查询过多，请稍后重试".to_string(),
            Self::GreptimeDB(_) | Self::ClickHouse(_) => "数据库查询失败".to_string(),
            Self::Config(_) => "配置错误".to_string(),
            Self::Http(_) => "网络请求失败".to_string(),
        })
    }
}
impl IntoResponse for AnalyticsError {
    fn into_response(self) -> Response {
        ErrorResponse::into_response(self)
    }
}
impl From<SanitizationError> for AnalyticsError {
    fn from(e: SanitizationError) -> Self {
        Self::Core(CoreError::Validation(e.0))
    }
}
