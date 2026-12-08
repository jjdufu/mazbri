use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductConfig {
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl_secs: u64,
    #[serde(default = "default_cache_size")]
    pub cache_size: usize,
    #[serde(default)]
    pub stale_grace_secs: Option<u64>,
    #[serde(default)]
    pub lookup_wait_budget_ms: Option<u64>,
}
impl Default for ProductConfig {
    fn default() -> Self {
        Self {
            cache_ttl_secs: default_cache_ttl(),
            cache_size: default_cache_size(),
            stale_grace_secs: None,
            lookup_wait_budget_ms: None,
        }
    }
}
fn default_cache_ttl() -> u64 {
    300
}
fn default_cache_size() -> usize {
    50_000
}
