use crate::registry::error::RegistryResult;
use crate::registry::traits::ConfigHandler;
use crate::registry::types::{ConfigPush, ConfigPushResult};
use std::sync::Arc;
pub struct ConfigPipeline {
    config_handler: Arc<dyn ConfigHandler>,
}
impl ConfigPipeline {
    pub fn new(config_handler: Arc<dyn ConfigHandler>) -> Self {
        Self { config_handler }
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn process_config_change(
        &self,
        push: &ConfigPush,
    ) -> RegistryResult<ConfigPushResult> {
        let mut validated_config = match self.config_handler.validate(&push.content).await {
            Ok(config) => config,
            Err(e) => {
                return Ok(ConfigPushResult {
                    accepted: false,
                    applied: false,
                    version: push.version,
                    message: Some(format!("validate failed: {e}")),
                });
            }
        };
        if validated_config.version == 0 {
            validated_config.version = push.version;
        }
        match self.config_handler.apply(&validated_config).await {
            Ok(apply_result) if apply_result.success => Ok(ConfigPushResult {
                accepted: true,
                applied: true,
                version: push.version,
                message: apply_result.message,
            }),
            Ok(apply_result) => Ok(ConfigPushResult {
                accepted: true,
                applied: false,
                version: push.version,
                message: apply_result.message,
            }),
            Err(apply_err) => Ok(ConfigPushResult {
                accepted: true,
                applied: false,
                version: push.version,
                message: Some(format!("config apply failed: {apply_err}")),
            }),
        }
    }
}
