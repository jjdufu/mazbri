use crate::error::ApiError;
use crate::services::license::ensure_license_issuance_allowed;
use mazbri_core::crypto::supplier_secrets::{
    RootMaterialKeyring, clear_root_material_keyring, install_root_material_keyring,
};
use mazbri_core::crypto::tenant_key::{RootProtectionKeyring, RootProtectionMaterialBundle};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;

const ROOT_MATERIAL_CACHE_TTL: Duration = Duration::from_secs(60);

fn clone_api_error(err: &ApiError) -> ApiError {
    match err {
        ApiError::Unauthorized => ApiError::Unauthorized,
        ApiError::Forbidden => ApiError::Forbidden,
        ApiError::LicenseIssuanceNotAllowed => ApiError::LicenseIssuanceNotAllowed,
        ApiError::SuperAdminProtected => ApiError::SuperAdminProtected,
        ApiError::CoreServiceConfigProtected => ApiError::CoreServiceConfigProtected,
        ApiError::ConfigInUse => ApiError::ConfigInUse,
        ApiError::SupplierCodeExists(s) => ApiError::SupplierCodeExists(s.clone()),
        ApiError::ChannelCodeOwnedByOtherSupplier(s) => {
            ApiError::ChannelCodeOwnedByOtherSupplier(s.clone())
        }
        ApiError::RouteConflict(s) => ApiError::RouteConflict(s.clone()),
        ApiError::ConfigConflict(s) => ApiError::ConfigConflict(s.clone()),
        ApiError::TenantConflict(s) => ApiError::TenantConflict(s.clone()),
        ApiError::UnprocessableEntity(s) => ApiError::UnprocessableEntity(s.clone()),
        ApiError::Core(core_err) => ApiError::internal(core_err.to_string()),
    }
}

struct RootCache<T> {
    cache: moka::future::Cache<String, T>,
}

impl<T: Clone + Send + Sync + 'static> RootCache<T> {
    fn new(ttl: Duration) -> Self {
        Self {
            cache: moka::future::Cache::builder()
                .time_to_live(ttl)
                .max_capacity(64)
                .build(),
        }
    }

    fn normalize_key(base_url: &str) -> String {
        base_url.trim().trim_end_matches('/').to_string()
    }

    async fn get_or_fetch<F, Fut>(&self, base_url: &str, fetch: F) -> Result<T, ApiError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let key = Self::normalize_key(base_url);
        self.cache
            .try_get_with(key, fetch())
            .await
            .map_err(|err| clone_api_error(&err))
    }

    async fn invalidate(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks().await;
    }
}

type RootMaterialCache = RootCache<RootProtectionMaterialBundle>;
type RootKeyringCache = RootCache<RootProtectionKeyring>;

static ROOT_MATERIAL_CACHE: LazyLock<RootMaterialCache> =
    LazyLock::new(|| RootMaterialCache::new(ROOT_MATERIAL_CACHE_TTL));
static ROOT_KEYRING_CACHE: LazyLock<RootKeyringCache> =
    LazyLock::new(|| RootKeyringCache::new(ROOT_MATERIAL_CACHE_TTL));
static PAYLOAD_KEYRINGS: LazyLock<StdMutex<Vec<Weak<mazbri_payload_vault::KeyringProvider>>>> =
    LazyLock::new(|| StdMutex::new(Vec::new()));

/// 注册进程级报文库密钥环提供者，供根授权材料失效时联动清理。
pub fn register_payload_keyring(provider: &Arc<mazbri_payload_vault::KeyringProvider>) {
    let mut guard = PAYLOAD_KEYRINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.retain(|weak| weak.strong_count() > 0);
    guard.push(Arc::downgrade(provider));
}

/// 主动清空根授权保护材料短缓存与进程级密钥环（导入/更新/Rekey 根许可证后调用）。
pub async fn invalidate_root_material_cache() {
    ROOT_MATERIAL_CACHE.invalidate().await;
    ROOT_KEYRING_CACHE.invalidate().await;
    clear_root_material_keyring();
    let providers: Vec<Arc<mazbri_payload_vault::KeyringProvider>> = {
        let mut guard = PAYLOAD_KEYRINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|weak| weak.strong_count() > 0);
        guard.iter().filter_map(Weak::upgrade).collect()
    };
    for provider in providers {
        provider.invalidate();
    }
}

/// 获取根授权保护材料包（进程内 60s 短缓存，消除租户与 API Key 批量初始化重复内网连读）。
///
/// # Errors
///
/// 底层依赖（网络、序列化或参数校验）失败时返回错误。
pub async fn fetch_root_material_bundle(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<RootProtectionMaterialBundle, ApiError> {
    ROOT_MATERIAL_CACHE
        .get_or_fetch(base_url, || async {
            mazbri_core::crypto::tenant_key::fetch_root_protection_material_bundle(
                client, base_url, token,
            )
            .await
            .map_err(|error| {
                ApiError::internal(format!(
                    "Failed to fetch root protection materials: {error}"
                ))
            })
        })
        .await
}

/// 获取完整多版本根保护密钥环（进程内 60s 短缓存，启动期零预拉，按需懒加载）。
///
/// # Errors
///
/// `cert-service` 网络请求失败、尚未导入许可证或序列化失败时返回错误。
pub async fn fetch_root_protection_keyring_cached(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<RootProtectionKeyring, ApiError> {
    ROOT_KEYRING_CACHE
        .get_or_fetch(base_url, || async {
            mazbri_core::crypto::tenant_key::fetch_root_protection_keyring(client, base_url, token)
                .await
                .map_err(|error| {
                    ApiError::internal(format!("Failed to fetch root protection keyring: {error}"))
                })
        })
        .await
}

/// 强制失效缓存并重新拉取、装载进程共享 `RootMaterialKeyring`（许可证导入或 `Rekey` 后立即调用）。
///
/// # Errors
///
/// 拉取或构造密钥环失败时返回错误。
pub async fn refresh_root_material_keyring(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<Arc<RootMaterialKeyring>, ApiError> {
    invalidate_root_material_cache().await;
    let protection = fetch_root_protection_keyring_cached(client, base_url, token).await?;
    let keyring = RootMaterialKeyring::from_protection_keyring(&protection)
        .map_err(|e| ApiError::internal(format!("Invalid root material keyring: {e}")))?;
    let installed = install_root_material_keyring(keyring);
    let providers: Vec<Arc<mazbri_payload_vault::KeyringProvider>> = {
        let mut guard = PAYLOAD_KEYRINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|weak| weak.strong_count() > 0);
        guard.iter().filter_map(Weak::upgrade).collect()
    };
    for provider in providers {
        provider.store(Arc::clone(&installed));
    }
    Ok(installed)
}

/// 按显式 `(base_url, token)` 懒加载写入态 `RootMaterialKeyring`。
///
/// # Errors
///
/// 许可证禁止新签发或根密钥环拉取失败时返回错误。
pub async fn ensure_root_material_keyring_for_write_raw(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<Arc<RootMaterialKeyring>, ApiError> {
    ensure_license_issuance_allowed(client, base_url, token).await?;
    let protection = fetch_root_protection_keyring_cached(client, base_url, token).await?;
    if !protection.issuance_allowed {
        return Err(ApiError::license_issuance_not_allowed());
    }
    let keyring = RootMaterialKeyring::from_protection_keyring(&protection)
        .map_err(|e| ApiError::internal(format!("Invalid root material keyring: {e}")))?;
    Ok(install_root_material_keyring(keyring))
}

/// 按显式 `(base_url, token)` 懒加载读取态 `RootMaterialKeyring`。
///
/// # Errors
///
/// 根密钥环拉取或构造失败时返回错误。
pub async fn ensure_root_material_keyring_for_read_raw(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<Arc<RootMaterialKeyring>, ApiError> {
    let protection = fetch_root_protection_keyring_cached(client, base_url, token).await?;
    let keyring = RootMaterialKeyring::from_protection_keyring(&protection)
        .map_err(|e| ApiError::internal(format!("Invalid root material keyring: {e}")))?;
    Ok(install_root_material_keyring(keyring))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_bundle(ver: &str) -> RootProtectionMaterialBundle {
        RootProtectionMaterialBundle {
            current_key_version: ver.to_string(),
            wrapping_key_id: "wrap-1".to_string(),
            master_key: "master".to_string(),
            integrity_key: "integrity".to_string(),
        }
    }

    #[tokio::test]
    async fn caches_bundle_within_ttl_and_invalidates_on_demand() {
        let cache = RootMaterialCache::new(Duration::from_secs(60));
        let calls = Arc::new(AtomicUsize::new(0));

        let b1 = cache
            .get_or_fetch("http://cert:9100/", || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(sample_bundle("v1"))
                }
            })
            .await
            .expect("first fetch");
        assert_eq!(b1.current_key_version, "v1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let b2 = cache
            .get_or_fetch("http://cert:9100", || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(sample_bundle("v2"))
                }
            })
            .await
            .expect("cached fetch");
        assert_eq!(b2.current_key_version, "v1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cache.invalidate().await;
        let b3 = cache
            .get_or_fetch("http://cert:9100", || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(sample_bundle("v2"))
                }
            })
            .await
            .expect("post-invalidate fetch");
        assert_eq!(b3.current_key_version, "v2");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn invalidate_root_material_cache_clears_registered_payload_keyring() {
        let kr = RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x11u8; 32])],
        )
        .expect("keyring");
        let provider = Arc::new(mazbri_payload_vault::KeyringProvider::from_static_keyring(
            kr,
        ));
        assert!(provider.current().is_some());
        register_payload_keyring(&provider);
        invalidate_root_material_cache().await;
        assert!(provider.current().is_none());
    }
}
