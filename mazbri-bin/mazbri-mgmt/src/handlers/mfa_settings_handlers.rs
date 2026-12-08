use super::AppState;
use crate::services::mfa_settings_service as service;
use axum::extract::State;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct MfaSettingsResponse {
    pub totp_issuer: String,
    pub totp_digits: i32,
    pub totp_period: i32,
    pub backup_codes_count: i32,
    pub updated_at: Option<String>,
}

pub async fn get_mfa_settings(State(state): State<AppState>) -> axum::response::Response {
    service::get_settings(&state.admin_db).await
}
