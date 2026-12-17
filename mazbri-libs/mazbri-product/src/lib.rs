pub mod config;
pub mod fingerprint;
pub mod model;
pub mod service;
pub use config::ProductConfig;
pub use fingerprint::{compute_biz_fingerprint, resolve_cbpro_scope_key};
pub use model::{
    CBProLatencySimulation, CBProPolicyConfig, PolicyBoolFlag, Product, TenantProduct,
    TenantProductConfig, validate_cbpro_policy_config,
};
pub use service::{
    ProductLookupError, ProductLookupOutcome, ProductLookupSource, ProductService,
    TenantCacheConfigSnapshot,
};
