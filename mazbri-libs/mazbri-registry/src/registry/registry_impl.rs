use crate::http_config_client::{HttpConfigClient, HttpConfigClientError};
use crate::registry::connection::ConnectionManager;
use crate::registry::error::{RegistryError, RegistryResult};
use crate::registry::heartbeat::RevocationSyncTarget;
use crate::registry::types::{RegistryHeartbeatResponse, ServiceMetadata};
use mazbri_core::CoreError;
use mazbri_core::config::ValidateConfig;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// 心跳检测到配置版本变更时的轻量 TOML 校验钩子（仅校验与日志提示，不做运行期热替换）。
pub type ConfigValidator = Arc<dyn Fn(&str) -> RegistryResult<()> + Send + Sync>;

/// 为实现 `DeserializeOwned + ValidateConfig` 的配置类型构造轻量 TOML 校验钩子。
#[must_use]
pub fn toml_config_validator<T>() -> ConfigValidator
where
    T: DeserializeOwned + ValidateConfig + 'static,
{
    Arc::new(|content: &str| {
        let config: T = toml::from_str(content)
            .map_err(|e| RegistryError::ConfigInvalid(format!("TOML 解析失败: {e}")))?;
        config
            .validate()
            .map_err(|e| RegistryError::ConfigValidationFailed(format!("配置验证失败: {e}")))?;
        Ok(())
    })
}

pub struct ConfigCenterRegistry {
    http_client: Arc<HttpConfigClient>,
    config_validator: Option<ConfigValidator>,
    connection_manager: Arc<ConnectionManager>,
    metadata: Arc<parking_lot::RwLock<ServiceMetadata>>,
    ready: AtomicBool,
    shutdown_token: CancellationToken,
    heartbeat_handle: tokio::sync::RwLock<Option<tokio::task::JoinHandle<()>>>,
    check_mutex: Arc<Mutex<()>>,
    revocation_sync: Option<Arc<RevocationSyncTarget>>,
}

impl ConfigCenterRegistry {
    #[must_use]
    pub fn new(http_client: Arc<HttpConfigClient>, metadata: ServiceMetadata) -> Self {
        Self {
            http_client,
            config_validator: None,
            connection_manager: Arc::new(ConnectionManager::new()),
            metadata: Arc::new(parking_lot::RwLock::new(metadata)),
            ready: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
            heartbeat_handle: tokio::sync::RwLock::new(None),
            check_mutex: Arc::new(Mutex::new(())),
            revocation_sync: None,
        }
    }

    #[must_use]
    pub fn with_config_validator(mut self, validator: ConfigValidator) -> Self {
        self.config_validator = Some(validator);
        self
    }

    #[must_use]
    pub fn with_revocation_sync(
        mut self,
        cert_handle: mazbri_tls::ManagedCertHandle,
        cert_client: Arc<mazbri_tls::CertClient>,
    ) -> Self {
        self.revocation_sync = Some(Arc::new(RevocationSyncTarget {
            cert_handle,
            cert_client,
        }));
        self
    }

    /// # Errors
    ///
    /// 节点注册请求失败时返回错误。
    pub async fn register(&self, metadata: &ServiceMetadata) -> RegistryResult<()> {
        let resp = match self
            .http_client
            .register_node(
                metadata.ip.clone(),
                metadata.port,
                metadata.health_check_url.clone(),
                metadata.started_at,
            )
            .await
        {
            Ok(resp) => {
                self.connection_manager.mark_connected();
                resp
            }
            Err(err) => {
                self.connection_manager.mark_disconnected();
                return Err(Self::map_http_error(err));
            }
        };
        {
            let mut meta = self.metadata.write();
            *meta = metadata.clone();
            if meta.config_version == 0 && resp.config_version > 0 {
                meta.config_version = resp.config_version;
            }
        }
        info!(
            service = %metadata.service_name,
            ip = %metadata.ip,
            port = metadata.port,
            "节点注册成功"
        );
        Ok(())
    }

    /// # Errors
    ///
    /// 心跳请求失败时返回错误。
    pub async fn heartbeat(
        &self,
        ip: &str,
        port: u16,
    ) -> RegistryResult<RegistryHeartbeatResponse> {
        let resp = match self.http_client.send_heartbeat(ip, port).await {
            Ok(resp) => {
                if resp.success {
                    self.connection_manager.mark_connected();
                } else {
                    self.connection_manager.mark_disconnected();
                }
                resp
            }
            Err(err) => {
                self.connection_manager.mark_disconnected();
                return Err(Self::map_http_error(err));
            }
        };
        Ok(RegistryHeartbeatResponse {
            success: resp.success,
            error_message: resp.error_message,
            config_changed: resp.config_changed,
            latest_version: resp.latest_version,
        })
    }

    /// # Errors
    ///
    /// 底层依赖失败时返回错误。
    pub async fn start(&self) -> RegistryResult<()> {
        let handle = super::heartbeat::spawn_heartbeat_task(
            self.shutdown_token.clone(),
            self.http_client.clone(),
            self.metadata.clone(),
            self.config_validator.clone(),
            self.check_mutex.clone(),
            self.connection_manager.clone(),
            self.revocation_sync.clone(),
        );
        let mut handle_lock = self.heartbeat_handle.write().await;
        *handle_lock = Some(handle);
        self.ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// # Errors
    ///
    /// 优雅停止心跳任务失败时返回错误。
    pub async fn shutdown(&self) -> RegistryResult<()> {
        info!("开始关闭注册中心");
        self.shutdown_token.cancel();
        let timeout = Duration::from_secs(5);
        {
            let mut handle = self.heartbeat_handle.write().await;
            if let Some(h) = handle.take() {
                if tokio::time::timeout(timeout, h).await.is_ok() {
                    info!("心跳任务已停止");
                } else {
                    warn!("心跳任务超时未停止");
                }
            }
        }
        self.ready.store(false, Ordering::Relaxed);
        info!("注册中心已关闭");
        Ok(())
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn metadata(&self) -> ServiceMetadata {
        self.metadata.read().clone()
    }

    #[must_use]
    pub fn connection_manager(&self) -> &Arc<ConnectionManager> {
        &self.connection_manager
    }

    #[must_use]
    pub fn map_http_error(e: HttpConfigClientError) -> RegistryError {
        match e {
            HttpConfigClientError::Core(core) => RegistryError::Core(core),
            HttpConfigClientError::RequestFailed(msg) => {
                RegistryError::Core(CoreError::Internal(msg))
            }
            HttpConfigClientError::RegistrationFailed(msg) => RegistryError::ConfigApplyFailed(msg),
            other => RegistryError::ConfigApplyFailed(other.to_string()),
        }
    }
}
