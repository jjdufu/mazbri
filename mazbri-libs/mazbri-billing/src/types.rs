/// Shared worker queue settings for outbox consumers.
///
/// Production semantics:
/// - When the queue is non-empty, consumers drain continuously (no forced sleep).
/// - `idle_poll_ms` only applies when a fetch returns zero rows.
/// - Multiple `worker_loops` per process + multi-replica are safe via
///   `FOR UPDATE SKIP LOCKED`.
#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub max_retries: i32,
    pub retry_interval_secs: i64,
    pub batch_size: i32,
    /// Concurrent item processors within one batch.
    pub max_concurrency: usize,
    /// Parallel claim/process loops inside a single process.
    pub worker_loops: usize,
    /// Sleep only when queue is empty.
    pub idle_poll_ms: u64,
    /// Reclaim rows stuck in `processing` longer than this (crash recovery).
    pub stale_processing_secs: u64,
    pub worker_node_id: String,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            retry_interval_secs: 60,
            batch_size: 500,
            max_concurrency: 8,
            worker_loops: 2,
            idle_poll_ms: 100,
            stale_processing_secs: 120,
            worker_node_id: hostname::get().map_or_else(
                |_| "unknown".to_string(),
                |h| h.to_string_lossy().to_string(),
            ),
        }
    }
}

impl QueueConfig {
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        if self.batch_size < 1 {
            self.batch_size = 1;
        }
        if self.max_concurrency < 1 {
            self.max_concurrency = 1;
        }
        if self.worker_loops < 1 {
            self.worker_loops = 1;
        }
        if self.idle_poll_ms < 10 {
            self.idle_poll_ms = 10;
        }
        if self.stale_processing_secs < 30 {
            self.stale_processing_secs = 30;
        }
        if self.max_retries < 1 {
            self.max_retries = 1;
        }
        if self.retry_interval_secs < 1 {
            self.retry_interval_secs = 1;
        }
        self
    }
}
