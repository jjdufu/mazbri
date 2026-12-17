use crate::repositories::mfa_settings as repo;
use crate::response::ApiResponse;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sqlx::PgPool;
use tracing::error;

#[must_use]
pub fn validate_totp_issuer(issuer: &str) -> Option<axum::response::Response> {
    if issuer.trim().is_empty() {
        return Some(ApiResponse::err(
            StatusCode::BAD_REQUEST,
            "发行者名称不能为空",
        ));
    }
    None
}
fn row_to_json(row: &repo::MfaSettingsRow) -> serde_json::Value {
    serde_json::json!(
        { "totp_issuer" : row.totp_issuer, "totp_digits" : row.totp_digits, "totp_period" :
        row.totp_period, "backup_codes_count" : row.backup_codes_count, "updated_at" :
        row.updated_at, }
    )
}
pub async fn get_settings(db: &PgPool) -> axum::response::Response {
    match repo::get_mfa_settings(db).await {
        Ok(row) => {
            ApiResponse::ok(serde_json::json!({ "data" : row_to_json(& row) })).into_response()
        }
        Err(e) => {
            error!("Failed to get MFA settings: {}", e);
            ApiResponse::err(StatusCode::INTERNAL_SERVER_ERROR, "获取 MFA 设置失败")
        }
    }
}
