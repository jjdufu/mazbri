pub use crate::common::HealthResponse;
pub use crate::error::RpcError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TenantContext {
    pub tenant_id: String,
    pub tenant_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateApiKeyRequest {
    pub api_key: String,
    #[serde(default)]
    pub client_ip: Option<std::net::IpAddr>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ValidateApiKeyResponse {
    pub valid: bool,
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub api_key_prefix: String,
    /// `api_keys.id`：调用方凭证 ID，网关写进 JWT claim `api_key_id` 并记入访问日志。
    #[serde(default)]
    pub api_key_id: String,
    /// Scopes configured on the API key (e.g. `read`, `write`, `admin` or `api:*`).
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[tarpc::service]
pub trait AuthService {
    async fn validate_api_key(request: ValidateApiKeyRequest) -> ValidateApiKeyResponse;
    async fn health() -> HealthResponse;
}
