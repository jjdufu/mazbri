use crate::registry::error::{RegistryError, RegistryResult};
use crate::registry::traits::ConfigHandler;
use crate::registry::types::{ConfigApplyResult, ValidatedConfig};
use async_trait::async_trait;
use mazbri_core::config::ValidateConfig;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::marker::PhantomData;
use tracing::info;

pub struct TomlConfigHandler<T> {
    service_name: String,
    _marker: PhantomData<fn() -> T>,
}
impl<T> TomlConfigHandler<T> {
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            _marker: PhantomData,
        }
    }
}
fn compute_hash(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}
#[async_trait]
impl<T: DeserializeOwned + Clone + ValidateConfig + Send + Sync + 'static> ConfigHandler
    for TomlConfigHandler<T>
{
    async fn validate(&self, content: &str) -> RegistryResult<ValidatedConfig> {
        let config: T = toml::from_str(content)
            .map_err(|e| RegistryError::ConfigInvalid(format!("TOML 解析失败: {e}")))?;
        config
            .validate()
            .map_err(|e| RegistryError::ConfigValidationFailed(format!("配置验证失败: {e}")))?;
        Ok(ValidatedConfig {
            content: content.to_string(),
            version: 0,
            content_hash: compute_hash(content),
        })
    }
    async fn apply(&self, config: &ValidatedConfig) -> RegistryResult<ConfigApplyResult> {
        info!(
            service = %self.service_name,
            version = config.version,
            "配置已校验落库，需重启服务生效"
        );
        Ok(ConfigApplyResult {
            success: false,
            version: config.version,
            message: Some("配置已校验落库，需重启服务生效".to_string()),
        })
    }
}
