#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub initial_delay_ms: u64,
    pub max_retries: u32,
    pub multiplier: u32,
}
impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            initial_delay_ms: 100,
            max_retries: 3,
            multiplier: 2,
        }
    }
}
pub const DEFAULT_RETRY_CONFIG: RetryConfig = RetryConfig {
    initial_delay_ms: 100,
    max_retries: 3,
    multiplier: 2,
};
pub trait IsTransient {
    fn is_transient(&self) -> bool;
}
impl IsTransient for tarpc::client::RpcError {
    fn is_transient(&self) -> bool {
        !matches!(self, tarpc::client::RpcError::Server(_))
    }
}
