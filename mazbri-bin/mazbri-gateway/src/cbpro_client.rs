use crate::config::ServiceEndpoint;
use crate::tarpc_client::TarpcEndpointCache;
use mazbri_core::metrics::RpcMetricsChannel;
use mazbri_core::{CoreError, DEFAULT_RETRY_CONFIG, IsTransient, RetryConfig};
use mazbri_rpc::{
    CBProServiceClient, CBProServiceRequest, CBProServiceResponse, FallbackRequest,
    FallbackResponse, FallbackSource, RpcError, SnapshotLookupRequest, SnapshotLookupResponse,
    SnapshotPayload, StoreRequest, StoreResponse,
};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

type InstrumentedCBProClient =
    CBProServiceClient<RpcMetricsChannel<CBProServiceRequest, CBProServiceResponse>>;

/// Gateway-side `CBPro` RPC client.
///
/// Backed by [`TarpcEndpointCache`] with TTL rotation, single-flight connect,
/// 1s failure backoff, and `created_at`-guarded eviction on transient failures.
#[derive(Clone)]
pub struct CBProClient {
    endpoint: ServiceEndpoint,
    cache: TarpcEndpointCache<InstrumentedCBProClient, CBProServiceRequest, CBProServiceResponse>,
}

impl CBProClient {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn new_dynamic(
        endpoint: ServiceEndpoint,
        cert_handle: &mazbri_tls::ManagedCertHandle,
        tls_config: &mazbri_tls::TlsConfig,
        client_ttl_secs: u64,
    ) -> Result<Self, CoreError> {
        let tls_connector = mazbri_tls::TlsConnector::from_cert_handle(cert_handle, tls_config)
            .map_err(|e| CoreError::Tls(e.to_string()))?;
        let cache = TarpcEndpointCache::new(
            "CBPro",
            mazbri_core::ServiceName::Cbpro.as_str(),
            tls_connector,
            Duration::from_secs(client_ttl_secs.max(1)),
        );
        Ok(Self { endpoint, cache })
    }

    #[must_use]
    pub fn url(&self) -> &str {
        self.endpoint.url()
    }

    fn rpc_context(&self) -> tarpc::context::Context {
        let mut ctx = tarpc::context::current();
        ctx.deadline = Instant::now() + self.endpoint.timeout().max(Duration::from_millis(50));
        ctx
    }

    /// Run an RPC, reconnecting on transient transport failures using `created_at`-guarded eviction.
    async fn call_with_reconnect<T, F, Fut>(
        &self,
        config: &RetryConfig,
        op: F,
    ) -> Result<T, tarpc::client::RpcError>
    where
        F: Fn(InstrumentedCBProClient) -> Fut,
        Fut: std::future::Future<Output = Result<T, tarpc::client::RpcError>>,
    {
        let total_budget = self.endpoint.timeout().max(Duration::from_millis(50));
        let deadline = Instant::now() + total_budget;
        let url = self.endpoint.url();
        let mut attempt: u32 = 0;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(tarpc::client::RpcError::Shutdown);
            };
            let (client, created_at) =
                match tokio::time::timeout(remaining, self.cache.get_with_created_at(url)).await {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        if attempt < config.max_retries {
                            let delay_ms = config.initial_delay_ms.saturating_mul(
                                u64::from(config.multiplier).saturating_pow(attempt),
                            );
                            warn!(
                                attempt = attempt + 1,
                                max_retries = config.max_retries,
                                delay_ms,
                                error = %e,
                                "CBPro connect failed, retrying"
                            );
                            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                                return Err(tarpc::client::RpcError::Shutdown);
                            };
                            let sleep_dur = Duration::from_millis(delay_ms);
                            if sleep_dur >= left {
                                return Err(tarpc::client::RpcError::Shutdown);
                            }
                            tokio::time::sleep(sleep_dur).await;
                            attempt += 1;
                            continue;
                        }
                        return Err(tarpc::client::RpcError::Shutdown);
                    }
                    Err(_) => {
                        self.cache.record_backoff(url);
                        return Err(tarpc::client::RpcError::Shutdown);
                    }
                };

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(tarpc::client::RpcError::Shutdown);
            };
            match tokio::time::timeout(remaining, op(client)).await {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(e)) if e.is_transient() && attempt < config.max_retries => {
                    let delay_ms = config
                        .initial_delay_ms
                        .saturating_mul(u64::from(config.multiplier).saturating_pow(attempt));
                    warn!(
                        attempt = attempt + 1,
                        max_retries = config.max_retries,
                        delay_ms,
                        error = %e,
                        "Transient CBPro RPC error, evicting matching client and retrying"
                    );
                    self.cache.evict_if_created_at(url, created_at);
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(e);
                    };
                    let sleep_dur = Duration::from_millis(delay_ms);
                    if sleep_dur >= left {
                        return Err(e);
                    }
                    tokio::time::sleep(sleep_dur).await;
                    attempt += 1;
                }
                Ok(Err(e)) => {
                    if e.is_transient() {
                        self.cache.evict_if_created_at(url, created_at);
                    }
                    return Err(e);
                }
                Err(_) => {
                    self.cache.evict_if_created_at(url, created_at);
                    return Err(tarpc::client::RpcError::Shutdown);
                }
            }
        }
    }

    pub async fn get_fallback(&self, request: FallbackRequest) -> FallbackResponse {
        debug!(
            product_id = %request.product_id,
            tenant_id = %request.tenant_id,
            cache_key = %request.cache_key,
            "Requesting fallback data from CBPro service"
        );
        let rpc_result = self
            .call_with_reconnect(&DEFAULT_RETRY_CONFIG, |client| {
                let r = request.clone();
                let ctx = self.rpc_context();
                async move { client.get_fallback(ctx, r).await }
            })
            .await;

        match rpc_result {
            Ok(response) => {
                debug!(
                    available = response.available,
                    source = ?response.source,
                    "Received fallback response"
                );
                response
            }
            Err(e) => {
                warn!(error = %e, "CBPro service get_fallback failed after retries");
                FallbackResponse {
                    available: false,
                    data: None,
                    source: FallbackSource::None,
                    age_secs: None,
                    error: Some(RpcError::ServiceUnavailable {
                        service: mazbri_core::ServiceName::Cbpro.as_str().into(),
                        message: format!("CBPro service error: {e}"),
                    }),
                }
            }
        }
    }

    /// Lightweight connectivity probe (also used after reconnect to verify the channel).
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn health_check(&self) -> Result<(), String> {
        match self
            .call_with_reconnect(&DEFAULT_RETRY_CONFIG, |client| {
                let ctx = self.rpc_context();
                async move { client.health(ctx).await }
            })
            .await
        {
            Ok(resp) => {
                debug!(status = %resp.status, service = %resp.service, "CBPro health ok");
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn get_snapshot(&self, request: SnapshotLookupRequest) -> SnapshotLookupResponse {
        debug!(
            scope_key = %request.scope_key,
            product_id = %request.product_id,
            biz_fingerprint = %request.biz_fingerprint,
            allow_expired = request.allow_expired_for_fallback,
            "Requesting snapshot from CBPro service"
        );
        let rpc_result = self
            .call_with_reconnect(&DEFAULT_RETRY_CONFIG, |client| {
                let r = request.clone();
                let ctx = self.rpc_context();
                async move { client.get_snapshot(ctx, r).await }
            })
            .await;

        match rpc_result {
            Ok(response) => response,
            Err(e) => {
                warn!(error = %e, "CBPro service get_snapshot failed after retries");
                SnapshotLookupResponse {
                    hit: false,
                    is_expired: false,
                    payload: SnapshotPayload::None,
                    response_ct: String::new(),
                    response_sha256: String::new(),
                    upstream_at_unix_ms: 0,
                    expires_at_unix_ms: 0,
                    error: Some(RpcError::ServiceUnavailable {
                        service: mazbri_core::ServiceName::Cbpro.as_str().into(),
                        message: format!("CBPro service error: {e}"),
                    }),
                }
            }
        }
    }

    pub async fn store_response(&self, request: StoreRequest) -> StoreResponse {
        debug!(
            product_id = %request.product_id,
            cache_key = %request.cache_key,
            "Storing fallback data to CBPro service"
        );
        let rpc_result = self
            .call_with_reconnect(&DEFAULT_RETRY_CONFIG, |client| {
                let r = request.clone();
                let ctx = self.rpc_context();
                async move { client.store_response(ctx, r).await }
            })
            .await;

        match rpc_result {
            Ok(response) => {
                if response.success {
                    debug!(success = true, "CBPro store_response completed");
                } else {
                    warn!(
                        success = false,
                        error = ?response.error,
                        "CBPro store_response returned success=false"
                    );
                }
                response
            }
            Err(e) => {
                warn!(error = %e, "CBPro service store_response failed after retries");
                StoreResponse {
                    success: false,
                    cache_key: String::new(),
                    error: Some(RpcError::ServiceUnavailable {
                        service: mazbri_core::ServiceName::Cbpro.as_str().into(),
                        message: format!("CBPro service error: {e}"),
                    }),
                }
            }
        }
    }
}
