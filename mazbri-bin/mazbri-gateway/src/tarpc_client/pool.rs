use super::TarpcEndpointCache;
use crate::config::TarpcConfig;
use mazbri_core::metrics::RpcMetricsChannel;
use mazbri_core::{CoreError, ServiceName};
use mazbri_rpc::{
    AuthServiceClient, AuthServiceRequest, AuthServiceResponse, BillingServiceClient,
    BillingServiceRequest, BillingServiceResponse, CacheServiceClient, CacheServiceRequest,
    CacheServiceResponse, RateLimitServiceClient, RateLimitServiceRequest,
    RateLimitServiceResponse,
};
use std::time::{Duration, Instant};
use tracing::info;

type AuthClient = AuthServiceClient<RpcMetricsChannel<AuthServiceRequest, AuthServiceResponse>>;
type RateLimitClient =
    RateLimitServiceClient<RpcMetricsChannel<RateLimitServiceRequest, RateLimitServiceResponse>>;
type CacheClient = CacheServiceClient<RpcMetricsChannel<CacheServiceRequest, CacheServiceResponse>>;
type BillingClient =
    BillingServiceClient<RpcMetricsChannel<BillingServiceRequest, BillingServiceResponse>>;

#[derive(Clone)]
pub struct TarpcClientPool {
    auth: TarpcEndpointCache<AuthClient, AuthServiceRequest, AuthServiceResponse>,
    ratelimit:
        TarpcEndpointCache<RateLimitClient, RateLimitServiceRequest, RateLimitServiceResponse>,
    cache: TarpcEndpointCache<CacheClient, CacheServiceRequest, CacheServiceResponse>,
    billing: TarpcEndpointCache<BillingClient, BillingServiceRequest, BillingServiceResponse>,
    client_ttl_secs: u64,
    auth_timeout: Duration,
}

impl TarpcClientPool {
    /// 绑定 `ManagedCertHandle` 构造动态热重载客户端池。
    ///
    /// # Errors
    ///
    /// 证书句柄未加载或 TLS 配置非法时返回错误。
    pub fn new_with_cert_handle(
        _tls_ca_cert: &str,
        cert_handle: &mazbri_tls::ManagedCertHandle,
        tls_config: &mazbri_tls::TlsConfig,
        tarpc_config: &TarpcConfig,
        auth_timeout_ms: u64,
    ) -> Result<Self, CoreError> {
        let tls_connector = mazbri_tls::TlsConnector::from_cert_handle(cert_handle, tls_config)
            .map_err(|e| CoreError::Tls(e.to_string()))?;
        let client_ttl_secs = tarpc_config.client_ttl_secs.max(1);
        let client_ttl = Duration::from_secs(client_ttl_secs);
        let auth_timeout = Duration::from_millis(auth_timeout_ms.max(100));
        info!(
            "Dynamic TLS connector created for tarpc client pool (mTLS mandatory) \
             - timeouts: auth={}ms, ttl={}s",
            auth_timeout.as_millis(),
            client_ttl_secs
        );
        Ok(Self {
            auth: TarpcEndpointCache::new(
                "Auth",
                ServiceName::Auth.as_str(),
                tls_connector.clone(),
                client_ttl,
            ),
            ratelimit: TarpcEndpointCache::new(
                "RateLimit",
                ServiceName::Ratelimit.as_str(),
                tls_connector.clone(),
                client_ttl,
            ),
            cache: TarpcEndpointCache::new(
                "Cache",
                ServiceName::Cache.as_str(),
                tls_connector.clone(),
                client_ttl,
            ),
            billing: TarpcEndpointCache::new(
                "Billing",
                ServiceName::Billing.as_str(),
                tls_connector,
                client_ttl,
            ),
            client_ttl_secs,
            auth_timeout,
        })
    }

    #[must_use]
    pub fn auth_rpc_context(&self) -> tarpc::context::Context {
        Self::rpc_context(self.auth_timeout)
    }

    #[must_use]
    pub fn rpc_context(timeout: Duration) -> tarpc::context::Context {
        let mut ctx = tarpc::context::current();
        ctx.deadline = Instant::now() + timeout.max(Duration::from_millis(50));
        ctx
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_auth_client_with_created_at(
        &self,
        addr: &str,
    ) -> Result<(AuthClient, Instant), CoreError> {
        self.auth.get_with_created_at(addr).await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_auth_client(&self, addr: &str) -> Result<AuthClient, CoreError> {
        self.auth.get(addr).await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_ratelimit_client(&self, addr: &str) -> Result<RateLimitClient, CoreError> {
        self.ratelimit.get(addr).await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_cache_client(&self, addr: &str) -> Result<CacheClient, CoreError> {
        self.cache.get(addr).await
    }

    /// 无阻塞快路径：命中未过期的缓存客户端直接返回，否则在单飞与失败退避约束下触发后台异步建连并立即返回 `None`（fail-open）。
    #[must_use]
    pub fn try_get_ready_cache_client(&self, addr: &str) -> Option<CacheClient> {
        self.cache.try_get_ready(addr)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_billing_client(&self, addr: &str) -> Result<BillingClient, CoreError> {
        self.billing.get(addr).await
    }

    /// 仅当当前缓存的 Auth 客户端创建时间精确匹配 `created_at` 时才驱逐，避免并发报错误删新建立的健康连接。
    pub fn remove_auth_client_if_created_at(&self, addr: &str, created_at: Instant) {
        if self.auth.evict_if_created_at(addr, created_at) {
            info!(addr = %addr, "Removed failed tarpc Auth client matching created_at");
        }
    }

    pub fn remove_client(&self, addr: &str) {
        self.auth.remove_matching(addr);
        self.ratelimit.remove_matching(addr);
        self.cache.remove_matching(addr);
        self.billing.remove_matching(addr);
        info!(addr = %addr, "Removed tarpc client");
    }

    pub fn cleanup_stale(&self) {
        let removed_count = self.auth.cleanup_stale()
            + self.ratelimit.cleanup_stale()
            + self.cache.cleanup_stale()
            + self.billing.cleanup_stale();
        if removed_count > 0 {
            info!("Cleaned up {} stale tarpc clients", removed_count);
        }
    }

    #[must_use]
    pub fn spawn_cleanup_task(&self) -> tokio::task::JoinHandle<()> {
        let pool = self.clone();
        let ttl_secs = self.client_ttl_secs.max(1);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(ttl_secs));
            loop {
                interval.tick().await;
                pool.cleanup_stale();
            }
        })
    }
}
