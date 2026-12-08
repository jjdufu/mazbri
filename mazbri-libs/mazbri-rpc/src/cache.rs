pub use crate::common::HealthResponse;
pub use crate::error::RpcError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetRequest {
    pub tenant_id: String,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GetResponse {
    pub found: bool,
    #[serde(with = "serde_bytes")]
    pub value: Vec<u8>,
    pub ttl_remaining: i64,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRequest {
    pub tenant_id: String,
    pub key: String,
    #[serde(with = "serde_bytes")]
    pub value: Vec<u8>,
    pub ttl_seconds: i32,
    /// Optional API path used to resolve tenant `api_ttl` when `ttl_seconds` is 0.
    #[serde(default)]
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SetResponse {
    pub success: bool,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[tarpc::service]
pub trait CacheService {
    async fn get(request: GetRequest) -> GetResponse;
    async fn set(request: SetRequest) -> SetResponse;
    async fn health() -> HealthResponse;
}
