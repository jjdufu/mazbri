use chrono::Utc;
use mazbri_cert::license::LicenseDecision;
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::ca::{CaManager, CaStore};
use crate::config::CertConfig;
use crate::db::CertificateRepository;
use crate::error::{CertError, CertResult};

#[derive(Clone)]
struct ActiveAuthRuntime {
    ca_manager: Arc<CaManager>,
    cert_config: Arc<CertConfig>,
    key_version: String,
}

pub struct BaseAuthorizationState {
    repo: Arc<CertificateRepository>,
    default_cert_config: CertConfig,
    runtime: RwLock<Option<ActiveAuthRuntime>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

impl BaseAuthorizationState {
    #[must_use]
    pub fn new(repo: Arc<CertificateRepository>) -> Self {
        Self::with_config_and_lock(
            repo,
            CertConfig::default(),
            Arc::new(tokio::sync::Mutex::new(())),
        )
    }

    #[must_use]
    pub fn with_config_and_lock(
        repo: Arc<CertificateRepository>,
        default_cert_config: CertConfig,
        refresh_lock: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        Self {
            repo,
            default_cert_config,
            runtime: RwLock::new(None),
            refresh_lock,
        }
    }

    #[must_use]
    pub fn default_cert_config(&self) -> &CertConfig {
        &self.default_cert_config
    }

    pub async fn active_key_version(&self) -> Option<String> {
        self.runtime
            .read()
            .await
            .as_ref()
            .map(|rt| rt.key_version.clone())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn require_issuance(&self) -> CertResult<Arc<CaManager>> {
        let pool = self.repo.get_pool();
        if crate::license_service::has_v3_state(pool).await? {
            let decision = crate::license_service::current_decision(pool, Utc::now()).await?;
            if !decision.issuance_allowed() {
                if decision.status == "grace" || decision.status == "expired" {
                    return Err(CertError::BaseAuthorizationExpired);
                }
                return Err(CertError::BaseAuthorizationNotActive);
            }
            if decision.key_version.as_deref() != self.active_key_version().await.as_deref() {
                self.restore_active_package_if_needed(pool).await?;
            }
        }
        self.require_ca_manager().await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn activate(
        &self,
        cert_config: CertConfig,
        key_version: String,
    ) -> CertResult<Arc<CaManager>> {
        validate_runtime_config(&cert_config)?;
        let cert_config = Arc::new(cert_config);
        let ca_store = CaStore::new(self.repo.clone(), cert_config.clone());
        let ca_manager = Arc::new(ca_store.initialize().await?);
        *self.runtime.write().await = Some(ActiveAuthRuntime {
            ca_manager: ca_manager.clone(),
            cert_config,
            key_version,
        });
        Ok(ca_manager)
    }

    pub async fn deactivate(&self) {
        *self.runtime.write().await = None;
    }

    /// 配置中心写入的许可证闸，判定见 `management_writes_decision`。
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn require_management_writes(&self) -> CertResult<()> {
        let decision =
            crate::license_service::current_decision(self.repo.get_pool(), Utc::now()).await?;
        management_writes_decision(&decision)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn require_ca_manager(&self) -> CertResult<Arc<CaManager>> {
        self.runtime
            .read()
            .await
            .as_ref()
            .map(|rt| rt.ca_manager.clone())
            .ok_or(CertError::BaseAuthorizationNotActive)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn require_cert_config(&self) -> CertResult<Arc<CertConfig>> {
        self.runtime
            .read()
            .await
            .as_ref()
            .map(|rt| rt.cert_config.clone())
            .ok_or(CertError::BaseAuthorizationNotActive)
    }

    /// # Errors
    ///
    /// 运行态尚未激活时返回 `BaseAuthorizationNotActive`。
    pub async fn require_runtime_config(&self) -> CertResult<(Arc<CertConfig>, String)> {
        self.runtime
            .read()
            .await
            .as_ref()
            .map(|rt| (rt.cert_config.clone(), rt.key_version.clone()))
            .ok_or(CertError::BaseAuthorizationNotActive)
    }

    pub async fn is_active(&self) -> bool {
        self.runtime.read().await.is_some()
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn restore_active_package_if_needed(&self, pool: &PgPool) -> CertResult<bool> {
        let Some(db_key_version) = crate::license_service::current_key_version(pool).await? else {
            return Ok(false);
        };
        if self.active_key_version().await.as_deref() == Some(db_key_version.as_str()) {
            return Ok(true);
        }
        let _guard = self.refresh_lock.lock().await;
        let Some(latest_db_key_version) = crate::license_service::current_key_version(pool).await?
        else {
            return Ok(false);
        };
        if self.active_key_version().await.as_deref() == Some(latest_db_key_version.as_str()) {
            return Ok(true);
        }
        crate::license_service::restore_v3(self, pool).await
    }
}

/// 有效期和宽限期内允许改配置：宽限期只停新签发，运维还得能改配置。
/// 未导入、未生效、安装编号不匹配返回 `BaseAuthorizationNotActive`，
/// 过期返回 BaseAuthorizationExpired，两者都映射成 403。
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn management_writes_decision(decision: &LicenseDecision) -> CertResult<()> {
    match decision.status.as_str() {
        "active" | "grace" => Ok(()),
        "expired" => Err(CertError::BaseAuthorizationExpired),
        _ => Err(CertError::BaseAuthorizationNotActive),
    }
}

fn validate_runtime_config(cert: &CertConfig) -> CertResult<()> {
    if cert
        .key_password
        .as_ref()
        .is_none_or(std::string::String::is_empty)
    {
        return Err(CertError::InvalidRequest(
            "key_password is required".to_string(),
        ));
    }
    if cert.ca_validity_days <= 0 || cert.cert_validity_days <= 0 {
        return Err(CertError::InvalidRequest(
            "certificate validity values must be positive".to_string(),
        ));
    }
    if cert.cert_validity_days >= cert.ca_validity_days {
        return Err(CertError::InvalidRequest(
            "cert_validity_days must be less than ca_validity_days".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::management_writes_decision;
    use crate::error::CertError;
    use mazbri_cert::license::{LicenseDecision, unconfigured_decision};

    fn with_status(status: &str) -> LicenseDecision {
        let mut decision = unconfigured_decision();
        decision.status = status.to_string();
        decision
    }

    #[test]
    fn active_and_grace_allow_config_writes() {
        assert!(management_writes_decision(&with_status("active")).is_ok());
        assert!(management_writes_decision(&with_status("grace")).is_ok());
    }

    #[test]
    fn expired_license_blocks_config_writes() {
        assert!(matches!(
            management_writes_decision(&with_status("expired")),
            Err(CertError::BaseAuthorizationExpired)
        ));
    }

    #[test]
    fn missing_or_invalid_license_blocks_config_writes() {
        for status in ["unconfigured", "invalid", "pending"] {
            assert!(
                matches!(
                    management_writes_decision(&with_status(status)),
                    Err(CertError::BaseAuthorizationNotActive)
                ),
                "{status}"
            );
        }
    }

    #[test]
    fn unconfigured_decision_blocks_config_writes() {
        assert!(matches!(
            management_writes_decision(&unconfigured_decision()),
            Err(CertError::BaseAuthorizationNotActive)
        ));
    }
}
