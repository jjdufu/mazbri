use anyhow::Result;
use mazbri_core::config::{ServiceConfig, ValidateConfig};
use serde::Deserialize;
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
        Ok(())
    }
}

impl RuntimeConfig {
    #[must_use]
    pub fn decision_ttl(&self) -> Duration {
        Duration::from_millis(self.decision_ttl_ms)
    }
}
