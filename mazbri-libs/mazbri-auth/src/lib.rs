mod api_key;
mod error;
mod extractor;
mod jwt_manager;
mod metrics;
mod tenant_security;
pub use api_key::{ApiKeyAuth, ApiKeyValidator};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
pub use error::{AuthError, AuthResult};
pub use extractor::{CredentialType, TenantContext, TenantId};
pub use jwt_manager::{JwtKeyError, JwtKeyManager, JwtKeyMaterial};
pub use tenant_security::{
    TenantAccessError, TenantSecuritySnapshot, TenantStatusAndWhitelistCache,
};

/// Dummy Argon2id PHC string aligned with real API-key cost (`m=19456, t=2, p=1`, ~19 MiB).
pub(crate) const DUMMY_API_KEY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$dXBnMy1nb2xkZW4tc2FsdA$KimnAyS/e91roaggNYSQ+w2GytdjpDbz3nnmqCM3cR4";
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn argon2_params() -> std::result::Result<argon2::Params, String> {
    argon2::Params::new(65536, 3, 4, Some(32))
        .map_err(|e| format!("Failed to create Argon2 params: {e}"))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn constant_time_argon2_verify(
    password: &[u8],
    hash_str: &str,
) -> std::result::Result<(), AuthError> {
    let parsed_hash = PasswordHash::new(hash_str);
    if let Ok(hash) = parsed_hash {
        Argon2::default()
            .verify_password(password, &hash)
            .map_err(|e| {
                AuthError::Core(mazbri_core::CoreError::Internal(format!(
                    "Password verification failed: {e}"
                )))
            })
    } else {
        // 哈希串无法解析时仍做一次同等代价的哑校验，避免按耗时区分“格式错误”和“口令错误”。
        if let Ok(dummy) = PasswordHash::new(DUMMY_API_KEY_HASH) {
            let _ = Argon2::default().verify_password(password, &dummy);
        }
        Err(AuthError::Core(mazbri_core::CoreError::Internal(
            "Password verification failed".to_string(),
        )))
    }
}
pub use mazbri_core::{CoreError, Result};
pub use metrics::{
    AUTH_FAILURES_TOTAL, AUTH_KEY_VALIDATION_TOTAL, AUTH_LOGIN_ATTEMPTS_TOTAL,
    AUTH_TOKEN_ISSUANCE_TOTAL, AUTH_VALIDATION_DURATION_SECONDS, AuthFailureReason,
    KeyValidationRecorder, LoginAttemptsRecorder, TokenRecorder, record_auth_failure,
    register_auth_metrics,
};
use sqlx::PgPool;
use std::sync::Arc;
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthServiceConfig {
    pub api_key_prefix_length: usize,
    pub enable_ip_whitelist: bool,
    pub validation_cache_ttl_secs: u64,
    /// Max entries in the API-key validation cache (0 = default `10_000`).
    #[serde(default = "default_validation_cache_max_entries")]
    pub validation_cache_max_entries: usize,
    /// Max concurrent legacy Argon2 verification tasks (0 = auto from `available_parallelism() * 2`).
    #[serde(default)]
    pub argon2_max_concurrency: usize,
}
fn default_validation_cache_max_entries() -> usize {
    10_000
}
impl Default for AuthServiceConfig {
    fn default() -> Self {
        Self {
            api_key_prefix_length: 8,
            enable_ip_whitelist: true,
            validation_cache_ttl_secs: 300,
            validation_cache_max_entries: default_validation_cache_max_entries(),
            argon2_max_concurrency: 0,
        }
    }
}
#[derive(Clone)]
pub struct AuthService {
    db: Arc<PgPool>,
    config: Arc<AuthServiceConfig>,
    api_key_validator: Arc<ApiKeyValidator>,
    tenant_security: TenantStatusAndWhitelistCache,
}
impl AuthService {
    #[must_use]
    pub fn new(db: Arc<PgPool>, config: AuthServiceConfig) -> Self {
        Self::with_whitelist_db(db.clone(), db, config)
    }
    /// 白名单表在平台库。认证库没有这张表时，检查和监听都必须走平台库连接。
    #[must_use]
    pub fn with_whitelist_db(
        db: Arc<PgPool>,
        whitelist_db: Arc<PgPool>,
        config: AuthServiceConfig,
    ) -> Self {
        let config = Arc::new(config);
        let api_key_validator = Arc::new(ApiKeyValidator::new(db.clone(), config.clone()));
        let tenant_security = TenantStatusAndWhitelistCache::new(whitelist_db);
        Self {
            db,
            config,
            api_key_validator,
            tenant_security,
        }
    }
    #[must_use]
    pub fn db(&self) -> &Arc<PgPool> {
        &self.db
    }
    #[must_use]
    pub fn config(&self) -> &AuthServiceConfig {
        &self.config
    }
    #[must_use]
    pub fn api_key_validator(&self) -> &Arc<ApiKeyValidator> {
        &self.api_key_validator
    }
    #[must_use]
    pub fn tenant_security(&self) -> &TenantStatusAndWhitelistCache {
        &self.tenant_security
    }
}

#[cfg(test)]
mod argon2_golden_tests {
    use super::{argon2_params, constant_time_argon2_verify};
    use argon2::{Algorithm, Argon2, PasswordHasher, Version};

    const PASSWORD: &[u8] = b"upg3-golden-password";
    /// PHC 串里的盐 `dXBnMy1nb2xkZW4tc2FsdA` 即这 16 字节的无填充 B64。
    const SALT: &[u8] = b"upg3-golden-salt";
    /// argon2 0.5 生成：管理员口令参数（`argon2_params`，m=65536,t=3,p=4）。
    const ADMIN_PHC: &str = "$argon2id$v=19$m=65536,t=3,p=4$dXBnMy1nb2xkZW4tc2FsdA$5HG3l2UtlXrjU5Yh9KQGivM/zwrd9fWszuMmmn78REE";
    /// argon2 0.5 生成：API Key 使用的 `Argon2::default()`（m=19456,t=2,p=1）。
    const API_KEY_PHC: &str = "$argon2id$v=19$m=19456,t=2,p=1$dXBnMy1nb2xkZW4tc2FsdA$KimnAyS/e91roaggNYSQ+w2GytdjpDbz3nnmqCM3cR4";

    #[test]
    fn hashes_with_fixed_salt_match_pre_upgrade_phc() {
        let admin = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            argon2_params().expect("params"),
        )
        .hash_password_with_salt(PASSWORD, SALT)
        .expect("hash")
        .to_string();
        assert_eq!(admin, ADMIN_PHC);
        let api_key = Argon2::default()
            .hash_password_with_salt(PASSWORD, SALT)
            .expect("hash")
            .to_string();
        assert_eq!(api_key, API_KEY_PHC);
    }

    #[test]
    fn pre_upgrade_phc_strings_still_verify() {
        for phc in [ADMIN_PHC, API_KEY_PHC] {
            constant_time_argon2_verify(PASSWORD, phc).expect("old hash verifies");
            assert!(constant_time_argon2_verify(b"wrong-password", phc).is_err());
        }
    }
}
