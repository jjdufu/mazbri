use super::{ApiError, AppState, ensure_license_issuance_allowed};

pub(crate) const MAX_PROXY_BODY_BYTES: usize = 1024 * 1024;
#[derive(Clone)]
pub struct CertProxyConfig {
    pub cert_service_url: String,
    pub timeout_secs: u64,
    pub cert_service_token: String,
}
pub(crate) async fn require_license_issuance(state: &AppState) -> Result<(), ApiError> {
    ensure_license_issuance_allowed(
        &state.cert_http_client,
        &state.cert_service.url,
        &state.cert_service.token,
    )
    .await
}

pub(crate) const FORBIDDEN_CERT: &str = "仅超级管理员可以访问证书管理";
