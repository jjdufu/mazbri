pub use mazbri_auth::{TenantAccessError, TenantSecuritySnapshot, TenantStatusAndWhitelistCache};

/// Exact inbound HTTP body byte count captured after `axum::body::to_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActualRequestBytes(pub usize);
