pub use mazbri_core::config::ServiceMetadata;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryHeartbeatResponse {
    pub success: bool,
    pub error_message: String,
    pub config_changed: bool,
    pub latest_version: i32,
}
