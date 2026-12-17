use anyhow::Result;
use mazbri_core::config::{ServiceConfig, ValidateConfig};
use serde::Deserialize;
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CBProExtServiceConfig {
    pub server: mazbri_core::ServerConfig,
    pub platform_database: mazbri_core::DatabaseConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub admin: mazbri_admin::AdminConfig,
    #[serde(default)]
    pub redis: Option<mazbri_core::redis::RedisConfig>,
    #[serde(default)]
    pub payload_vault: Option<mazbri_payload_vault::VaultConfig>,
    #[serde(default)]
    pub payload_archive: Option<ArchiveConsumerConfig>,
    #[serde(default)]
    pub ssrf: mazbri_core::net::SsrfConfig,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveConsumerConfig {
    #[serde(default)]
    pub brokers: Vec<String>,
    #[serde(default = "default_archive_topic")]
    pub topic: String,
    #[serde(default = "default_archive_partitions")]
    pub partitions: i32,
    #[serde(default)]
    pub sasl_mechanism: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_fetch_max_bytes")]
    pub fetch_max_bytes: i32,
    #[serde(default = "default_hot_cache_max_ttl_secs")]
    pub hot_cache_max_ttl_secs: u64,
    #[serde(default = "default_fallback_grace_secs")]
    pub fallback_grace_secs: u64,
    #[serde(default = "default_snapshot_retention_days")]
    pub snapshot_retention_days: u32,
    #[serde(default = "default_gc_interval_secs")]
    pub gc_interval_secs: u64,
    #[serde(default = "default_gc_batch_size")]
    pub gc_batch_size: i64,
}

impl fmt::Debug for ArchiveConsumerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveConsumerConfig")
            .field("brokers", &self.brokers)
            .field("topic", &self.topic)
            .field("partitions", &self.partitions)
            .field("sasl_mechanism", &self.sasl_mechanism)
            .field("username", &self.username)
            .field(
                "password",
                if self.password.is_empty() {
                    &""
                } else {
                    &"<REDACTED>"
                },
            )
            .field("fetch_max_bytes", &self.fetch_max_bytes)
            .field("hot_cache_max_ttl_secs", &self.hot_cache_max_ttl_secs)
            .field("fallback_grace_secs", &self.fallback_grace_secs)
            .field("snapshot_retention_days", &self.snapshot_retention_days)
            .field("gc_interval_secs", &self.gc_interval_secs)
            .field("gc_batch_size", &self.gc_batch_size)
            .finish()
    }
}

fn default_archive_topic() -> String {
    "mazbri-payload-archive".to_string()
}
fn default_archive_partitions() -> i32 {
    6
}
fn default_fetch_max_bytes() -> i32 {
    8_388_608
}
fn default_hot_cache_max_ttl_secs() -> u64 {
    86_400
}
fn default_fallback_grace_secs() -> u64 {
    86_400
}
fn default_snapshot_retention_days() -> u32 {
    90
}
fn default_gc_interval_secs() -> u64 {
    300
}
fn default_gc_batch_size() -> i64 {
    500
}

impl Default for ArchiveConsumerConfig {
    fn default() -> Self {
        Self {
            brokers: Vec::new(),
            topic: default_archive_topic(),
            partitions: default_archive_partitions(),
            sasl_mechanism: String::new(),
            username: String::new(),
            password: String::new(),
            fetch_max_bytes: default_fetch_max_bytes(),
            hot_cache_max_ttl_secs: default_hot_cache_max_ttl_secs(),
            fallback_grace_secs: default_fallback_grace_secs(),
            snapshot_retention_days: default_snapshot_retention_days(),
            gc_interval_secs: default_gc_interval_secs(),
            gc_batch_size: default_gc_batch_size(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default = "default_runtime_decision_ttl_ms")]
    pub decision_ttl_ms: u64,
    #[serde(default = "default_max_runtime_entries")]
    pub max_runtime_entries: usize,
    #[serde(default = "default_latency_baseline_ms")]
    pub default_latency_baseline_ms: u64,
}

fn default_runtime_decision_ttl_ms() -> u64 {
    5_000
}
fn default_max_runtime_entries() -> usize {
    100_000
}
fn default_latency_baseline_ms() -> u64 {
    120
}

impl ServiceConfig for CBProExtServiceConfig {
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

impl ValidateConfig for CBProExtServiceConfig {
    fn validate(&self) -> Result<()> {
        if self.platform_database.credentials_file.is_none()
            && (self.platform_database.username.is_none()
                || self.platform_database.password.is_none())
        {
            anyhow::bail!(
                "platform_database requires 'username'+'password' or 'credentials_file' \
                 / platform_database 需要 'username'+'password' 或 'credentials_file'"
            );
        }
        if self.runtime.decision_ttl_ms == 0 {
            anyhow::bail!("runtime.decision_ttl_ms must be greater than 0");
        }
        if self.runtime.max_runtime_entries == 0 {
            anyhow::bail!("runtime.max_runtime_entries must be greater than 0");
        }
        if self.runtime.default_latency_baseline_ms == 0 {
            anyhow::bail!("runtime.default_latency_baseline_ms must be greater than 0");
        }
        if let Some(ref redis) = self.redis {
            redis.validate()?;
        }
        if let Some(ref vault) = self.payload_vault {
            ValidateConfig::validate(vault)?;
        }
        if let Some(ref archive) = self.payload_archive {
            if archive.brokers.is_empty() {
                anyhow::bail!("payload_archive.brokers must not be empty");
            }
            if archive.topic.trim().is_empty() {
                anyhow::bail!("payload_archive.topic must not be empty");
            }
            if archive.partitions <= 0 {
                anyhow::bail!("payload_archive.partitions must be greater than 0");
            }
            if archive.fetch_max_bytes < 1024 {
                anyhow::bail!("payload_archive.fetch_max_bytes must be >= 1024");
            }
            if archive.hot_cache_max_ttl_secs == 0 {
                anyhow::bail!("payload_archive.hot_cache_max_ttl_secs must be > 0");
            }
            if archive.snapshot_retention_days == 0 {
                anyhow::bail!("payload_archive.snapshot_retention_days must be > 0");
            }
            if archive.gc_interval_secs == 0 {
                anyhow::bail!("payload_archive.gc_interval_secs must be > 0");
            }
            if archive.gc_batch_size <= 0 {
                anyhow::bail!("payload_archive.gc_batch_size must be > 0");
            }
            if self.payload_vault.is_none() {
                anyhow::bail!("payload_archive requires payload_vault to be configured");
            }
        }
        Ok(())
    }
}

impl RuntimeConfig {
    #[must_use]
    pub fn decision_ttl(&self) -> Duration {
        Duration::from_millis(self.decision_ttl_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_consumer_config_debug_redacts_password_and_rejects_unknown_fields() {
        let cfg: ArchiveConsumerConfig = serde_json::from_str(
            r#"{"brokers":["redpanda.local:9092"],"topic":"t","partitions":6,"sasl_mechanism":"SCRAM-SHA-256","username":"u","password":"super-secret-kafka-pw"}"#,
        )
        .expect("parse");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-kafka-pw"));
        assert!(dbg.contains("<REDACTED>"));
        assert_eq!(cfg.fetch_max_bytes, 8_388_608);
        assert_eq!(cfg.hot_cache_max_ttl_secs, 86_400);
        assert_eq!(cfg.fallback_grace_secs, 86_400);
        assert_eq!(cfg.snapshot_retention_days, 90);
        assert_eq!(cfg.gc_interval_secs, 300);
        assert_eq!(cfg.gc_batch_size, 500);

        let unknown = serde_json::from_str::<ArchiveConsumerConfig>(
            r#"{"brokers":["b:9092"],"extra":1}"#,
        );
        assert!(unknown.is_err());
    }
}
