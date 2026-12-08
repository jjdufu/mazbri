pub mod auth;
pub mod billing;
pub mod cache;
pub mod cbpro;
pub mod cbpro_ext;
pub mod code;
pub mod common;
pub mod error;
pub mod ratelimit;
pub mod serde_json_value_as_text;
pub use auth::{
    AuthService, AuthServiceClient, AuthServiceRequest, AuthServiceResponse, TenantContext,
    ValidateApiKeyRequest, ValidateApiKeyResponse,
};
pub use billing::{
    BillingService, BillingServiceClient, BillingServiceRequest, BillingServiceResponse,
};
pub use cache::{
    CacheService, CacheServiceClient, CacheServiceRequest, CacheServiceResponse,
    GetRequest as CacheGetRequest, GetResponse as CacheGetResponse, SetRequest as CacheSetRequest,
    SetResponse as CacheSetResponse,
};
pub use cbpro::{
    CBProService, CBProServiceClient, CBProServiceRequest, CBProServiceResponse, FallbackRequest,
    FallbackResponse, FallbackSource, StoreRequest, StoreResponse,
};
pub use cbpro_ext::{
    CBProExtService, CBProExtServiceClient, CBProExtServiceRequest, CBProExtServiceResponse,
    HealthResponse as CBProExtHealthResponse, ObservationRequest, ObservationResponse,
    RuntimeDecision, RuntimeDecisionRequest, RuntimeDecisionResponse,
};
pub use code::BillingCode;
pub use common::HealthResponse;
pub use error::RpcError;
pub use ratelimit::{
    AckControlCommandsRequest, AckControlCommandsResponse, ControlCommand,
    GetControlCommandsRequest, GetControlCommandsResponse, GetPolicySnapshotsRequest,
    GetPolicySnapshotsResponse, IngestUsageDeltasRequest, IngestUsageDeltasResponse,
    PolicySnapshot, RateLimitService, RateLimitServiceClient, RateLimitServiceRequest,
    RateLimitServiceResponse, UsageDelta,
};
pub use tarpc;
#[macro_export]
macro_rules! impl_health_check {
    ($service_name:expr) => {
        async fn health(self, _context: ::tarpc::context::Context) -> ::mazbri_rpc::HealthResponse {
            ::mazbri_rpc::HealthResponse {
                status: "ok".to_string(),
                service: $service_name.to_string(),
                timestamp: ::std::time::SystemTime::now()
                    .duration_since(::std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            }
        }
    };
}
