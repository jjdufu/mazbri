use anyhow::Result;
use mazbri_core::config::{ServiceConfig, ValidateConfig};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingServiceConfig {
    pub server: mazbri_core::ServerConfig,
    /// Write pool (charge workers, outbox, mutations).
    pub database: mazbri_core::DatabaseConfig,
    /// Optional dedicated read pool for balance precheck / reports.
    /// When omitted, reads share `database` (not recommended under high charge QPS).
    #[serde(default)]
    pub database_read: Option<mazbri_core::DatabaseConfig>,
    #[serde(default)]
    pub worker: WorkerConfig,
    #[serde(default)]
    pub admin: mazbri_admin::AdminConfig,
    /// L1: Redpanda usage-event consumer (`sink = "redpanda"` enables it).
    #[serde(default)]
    pub usage_events: mazbri_billing::UsageEventsConfig,
    /// L3: hourly access-log (`ClickHouse`) vs `usage_records` reconciliation.
    #[serde(default)]
    pub reconcile: mazbri_billing::ReconcileConfig,
    /// 计费链路健康自查（积压 / 最老记录年龄 / 死信 gauge）。
    #[serde(default)]
    pub pipeline_health: mazbri_billing::PipelineHealthConfig,
    /// 终态队列行清理（`usage_outbox.processed` / `usage_charge_queue.completed`）。
    #[serde(default)]
    pub cleanup: CleanupConfig,
}

impl ServiceConfig for BillingServiceConfig {
    fn admin_health(&self) -> Option<mazbri_core::config::AdminHealthEndpoint<'_>> {
        self.admin
            .enabled
            .then(|| mazbri_core::config::AdminHealthEndpoint {
                port: self.admin.port,
                path: &self.admin.health_path,
            })
    }
    fn server_config(&self) -> &mazbri_core::ServerConfig {
        &self.server
    }
}

impl ValidateConfig for BillingServiceConfig {
    fn validate(&self) -> Result<()> {
        self.worker.validate()?;
        self.cleanup.validate()?;
        mazbri_billing::validate_clickhouse_table_ident(&self.reconcile.clickhouse_table)
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupConfig {
    #[serde(default = "default_cleanup_enabled")]
    pub enabled: bool,
    /// 后台清理轮询周期（秒），默认 300。
    #[serde(default = "default_cleanup_interval_secs")]
    pub interval_secs: u64,
    /// `usage_outbox` 已处理行（`processed`）保留时长（秒），默认 72h。
    #[serde(default = "default_queue_retention_secs")]
    pub outbox_retention_secs: u64,
    /// `usage_charge_queue` 已完成行（`completed`）保留时长（秒），默认 72h。
    #[serde(default = "default_queue_retention_secs")]
    pub charge_queue_retention_secs: u64,
    /// 每批 `DELETE` 上限，默认 5000。
    #[serde(default = "default_cleanup_batch_size")]
    pub batch_size: i64,
    /// `usage_records` 按日分区保留天数（默认 95 天，覆盖最长 90 日账期与经营看板）。
    #[serde(default = "default_usage_records_retention_days")]
    pub usage_records_retention_days: i32,
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            enabled: default_cleanup_enabled(),
            interval_secs: default_cleanup_interval_secs(),
            outbox_retention_secs: default_queue_retention_secs(),
            charge_queue_retention_secs: default_queue_retention_secs(),
            batch_size: default_cleanup_batch_size(),
            usage_records_retention_days: default_usage_records_retention_days(),
        }
    }
}

impl CleanupConfig {
    fn validate(&self) -> Result<()> {
        if self.interval_secs < 5 {
            anyhow::bail!("cleanup.interval_secs must be >= 5");
        }
        if self.outbox_retention_secs < 60 {
            anyhow::bail!("cleanup.outbox_retention_secs must be >= 60");
        }
        if self.charge_queue_retention_secs < 60 {
            anyhow::bail!("cleanup.charge_queue_retention_secs must be >= 60");
        }
        if self.batch_size < 100 {
            anyhow::bail!("cleanup.batch_size must be >= 100");
        }
        if self.usage_records_retention_days < 1 {
            anyhow::bail!("cleanup.usage_records_retention_days must be >= 1");
        }
        Ok(())
    }
}

fn default_cleanup_enabled() -> bool {
    true
}
fn default_cleanup_interval_secs() -> u64 {
    300
}
fn default_queue_retention_secs() -> u64 {
    72 * 3600
}
fn default_cleanup_batch_size() -> i64 {
    5000
}
fn default_usage_records_retention_days() -> i32 {
    95
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    #[serde(default = "default_worker_enabled")]
    pub enabled: bool,
    /// Rows claimed per loop iteration.
    #[serde(default = "default_batch_size")]
    pub batch_size: i32,
    /// Concurrent processors inside one batch.
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: usize,
    /// Parallel drain loops per process (multi-replica still uses SKIP LOCKED).
    #[serde(default = "default_worker_loops")]
    pub worker_loops: usize,
    /// Sleep only when the queue is empty.
    #[serde(default = "default_idle_poll_ms")]
    pub idle_poll_ms: u64,
    /// Reclaim rows stuck in processing (crash recovery).
    #[serde(default = "default_stale_processing_secs")]
    pub stale_processing_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: i32,
    #[serde(default = "default_retry_interval_secs")]
    pub retry_interval_secs: i64,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            enabled: default_worker_enabled(),
            batch_size: default_batch_size(),
            max_concurrency: default_max_concurrency(),
            worker_loops: default_worker_loops(),
            idle_poll_ms: default_idle_poll_ms(),
            stale_processing_secs: default_stale_processing_secs(),
            max_retries: default_max_retries(),
            retry_interval_secs: default_retry_interval_secs(),
        }
    }
}

impl WorkerConfig {
    fn validate(&self) -> Result<()> {
        if self.batch_size < 1 {
            anyhow::bail!("worker.batch_size must be >= 1");
        }
        if self.max_concurrency < 1 {
            anyhow::bail!("worker.max_concurrency must be >= 1");
        }
        if self.worker_loops < 1 {
            anyhow::bail!("worker.worker_loops must be >= 1");
        }
        if self.idle_poll_ms < 10 {
            anyhow::bail!("worker.idle_poll_ms must be >= 10");
        }
        if self.stale_processing_secs < 30 {
            anyhow::bail!("worker.stale_processing_secs must be >= 30");
        }
        if self.max_retries < 1 {
            anyhow::bail!("worker.max_retries must be >= 1");
        }
        if self.retry_interval_secs < 1 {
            anyhow::bail!("worker.retry_interval_secs must be >= 1");
        }
        Ok(())
    }
}

fn default_worker_enabled() -> bool {
    true
}
fn default_batch_size() -> i32 {
    500
}
fn default_max_concurrency() -> usize {
    // Concurrent *tenant groups*, not individual charge rows.
    // 1 loop × 4, shared with the usage outbox, fits the write pool max of 10.
    4
}
fn default_worker_loops() -> usize {
    1
}
fn default_idle_poll_ms() -> u64 {
    100
}
fn default_stale_processing_secs() -> u64 {
    120
}
fn default_max_retries() -> i32 {
    3
}
fn default_retry_interval_secs() -> i64 {
    60
}

#[cfg(test)]
mod tests {
    use super::WorkerConfig;

    #[test]
    fn omitted_worker_defaults_fit_write_pool() {
        let worker = WorkerConfig::default();
        assert_eq!(worker.worker_loops, 1);
        assert_eq!(worker.max_concurrency, 4);
    }
}
