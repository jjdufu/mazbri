use crate::handlers::state::AppState;
use crate::middleware::auth::AdminClaims;
use crate::services::payload_vault::{
    self, PayloadExportRequest, PayloadStepUpRequest, PayloadVaultLookupRequest,
};
use axum::extract::State;
use axum::response::Response;
use axum::{Extension, Json};

/// `POST /stats/calls/payload/step-up`：静默 30 秒报文库二次提权。
pub async fn step_up_payload_vault(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Json(req): Json<PayloadStepUpRequest>,
) -> Response {
    payload_vault::step_up(&state, &claims, &req).await
}

/// `POST /stats/calls/payload`：静默明文预览点查。
pub async fn preview_payload_vault(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Json(req): Json<PayloadVaultLookupRequest>,
) -> Response {
    payload_vault::preview_payload(&state, &claims, &req).await
}

/// `POST /stats/calls/payload/export-ticket`：签发 90 秒一次性加密导出票据。
pub async fn create_payload_export_ticket(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Json(req): Json<PayloadVaultLookupRequest>,
) -> Response {
    payload_vault::create_export_ticket(&state, &claims, &req).await
}

/// `POST /stats/calls/payload/export`：原子核销票据并导出 `WinZip` AE-2 加密归档包。
pub async fn export_payload_vault_zip(
    State(state): State<AppState>,
    Extension(claims): Extension<AdminClaims>,
    Json(req): Json<PayloadExportRequest>,
) -> Response {
    payload_vault::export_encrypted_zip(&state, &claims, req).await
}
