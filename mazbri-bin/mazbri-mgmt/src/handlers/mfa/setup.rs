use super::super::AppState;
use super::super::types::MfaSetupRequest;
use crate::audit::extract_client_ip;
use crate::middleware::auth::extract_user_id_response;
use crate::services::mfa as svc;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, State},
    response::IntoResponse,
};
pub async fn mfa_setup(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::middleware::auth::AdminClaims>,
    headers: axum::http::HeaderMap,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<MfaSetupRequest>,
) -> axum::response::Response {
    let client_ip = extract_client_ip(&headers, Some(addr));
    let user_id = match extract_user_id_response(&claims) {
        Ok(uid) => uid,
        Err(e) => return e.into_response(),
    };
    svc::setup(svc::SetupParams {
        pool: &state.admin_db,
        redis: &state.redis,
        password_policy_cache: &state.password_policy_cache,
        mfa_cache: &state.mfa_cache,
        mfa_settings_cache: &state.mfa_settings_cache,
        audit: &state.audit,
        user_id,
        user_id_str: &claims.user_id,
        user_role: &claims.role,
        username: &claims.sub,
        sid: &claims.sid,
        current_password: &req.current_password,
        totp_issuer: req.totp_issuer.as_deref(),
        client_ip,
    })
    .await
}
