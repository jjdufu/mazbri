use anyhow::Result;
use mazbri_core::config::{ServiceConfig, ValidateConfig};
use serde::Deserialize;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CBProExtServiceConfig {
    pub server: mazbri_core::ServerConfig,
    #[serde(default)]
    pub platform_database: Option<mazbri_core::DatabaseConfig>,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    pub clients: ClientsConfig,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientsConfig {
    pub cbpro: ServiceEndpoint,
}

#[derive(Debug, Clone)]
pub struct ServiceEndpoint {
    pub url: String,
    pub timeout_ms: u64,
}

const fn default_endpoint_timeout_ms() -> u64 {
    10
}

/// 「字符串」或「`{ url, timeout_ms }` 对象（拒绝未知键）」两种写法。
impl<'de> Deserialize<'de> for ServiceEndpoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            url: String,
            #[serde(default = "default_endpoint_timeout_ms")]
            timeout_ms: u64,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            String(String),
            Object(Fields),
        }

        match Helper::deserialize(deserializer)? {
            Helper::String(url) => Ok(Self {
                url,
                timeout_ms: default_endpoint_timeout_ms(),
            }),
            Helper::Object(Fields { url, timeout_ms }) => Ok(Self { url, timeout_ms }),
        }
    }
}

impl ServiceEndpoint {
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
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
        if self.clients.cbpro.timeout().is_zero() {
            anyhow::bail!("clients.cbpro timeout_ms must be greater than 0");
        }
        if let Some(ref db) = self.platform_database
            && db.credentials_file.is_none()
            && (db.username.is_none() || db.password.is_none())
        {
            anyhow::bail!(
                "platform_database requires 'username'+'password' or 'credentials_file' \
                 / platform_database 需要 'username'+'password' 或 'credentials_file'"
            );
        }
        if self.platform_database.is_none() {
            anyhow::bail!("platform_database is required");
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
        if self.clients.cbpro.url.trim().is_empty() || !self.clients.cbpro.url.contains(':') {
            anyhow::bail!("clients.cbpro must be in host:port format");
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
