use crate::config::GreptimeConfig;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const GREPTIME_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const GREPTIME_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct GreptimeClient {
    base_url: String,
    username: String,
    password: String,
    client: reqwest::Client,
}

impl std::fmt::Debug for GreptimeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GreptimeClient")
            .field("base_url", &self.base_url)
            .field(
                "username",
                if self.username.is_empty() {
                    &""
                } else {
                    &"***"
                },
            )
            .field(
                "password",
                if self.password.is_empty() {
                    &""
                } else {
                    &"***"
                },
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LatencySnapshot {
    #[serde(default)]
    pub p50_ms: Option<f64>,
    #[serde(default)]
    pub p75_ms: Option<f64>,
    #[serde(default)]
    pub p95_ms: Option<f64>,
    #[serde(default)]
    pub qps: Option<f64>,
    #[serde(default)]
    pub error_rate: Option<f64>,
}

impl LatencySnapshot {
    #[must_use]
    pub fn has_quantiles(&self) -> bool {
        self.p50_ms.is_some() || self.p75_ms.is_some() || self.p95_ms.is_some()
    }
}

impl GreptimeClient {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn new(config: &GreptimeConfig) -> Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        let client = reqwest::Client::builder()
            .connect_timeout(GREPTIME_CONNECT_TIMEOUT)
            .timeout(GREPTIME_REQUEST_TIMEOUT)
            .build()?;
        Ok(Some(Self {
            base_url: config.http_url.trim_end_matches('/').to_string(),
            username: config.username.clone(),
            password: config.password.clone(),
            client,
        }))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn ping(&self) -> Result<bool> {
        let mut req = self.client.get(format!("{}/", self.base_url));
        if !self.username.is_empty() || !self.password.is_empty() {
            req = req.basic_auth(&self.username, Some(&self.password));
        }
        let response = req.send().await?;
        Ok(response.status().is_success())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn query_latency_snapshot(&self) -> Result<Option<LatencySnapshot>> {
        if !self.ping().await? {
            return Ok(None);
        }
        Ok(Some(LatencySnapshot::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_masks_greptime_credentials() {
        let cfg = GreptimeConfig {
            enabled: true,
            http_url: "http://127.0.0.1:4000".into(),
            username: "secret_user".into(),
            password: "secret_password".into(),
            query_interval_secs: 30,
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("secret_user"));
        assert!(!cfg_dbg.contains("secret_password"));
        assert!(cfg_dbg.contains("***"));

        let client = GreptimeClient::new(&cfg).expect("client").expect("enabled");
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains("secret_user"));
        assert!(!client_dbg.contains("secret_password"));
        assert!(client_dbg.contains("***"));
    }

    #[test]
    fn default_greptime_config_has_no_hardcoded_credentials() {
        let cfg: GreptimeConfig = serde_json::from_str("{}").expect("default json");
        assert_eq!(cfg.username, "");
        assert_eq!(cfg.password, "");
    }
}
