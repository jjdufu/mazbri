use crate::config::ServiceEndpoint;
use crate::tarpc_client::TarpcEndpointCache;
use mazbri_core::metrics::RpcMetricsChannel;
use mazbri_core::{CoreError, IsTransient};
use mazbri_rpc::{
    CBProExtServiceClient, CBProExtServiceRequest, CBProExtServiceResponse, ObservationRequest,
    ObservationResponse, RpcError, RuntimeDecisionRequest, RuntimeDecisionResponse,
};
use std::time::{Duration, Instant};
use tracing::warn;

type InstrumentedCBProExtClient =
    CBProExtServiceClient<RpcMetricsChannel<CBProExtServiceRequest, CBProExtServiceResponse>>;

/// Gateway-side CBPro-Ext RPC client backed by [`TarpcEndpointCache`].
#[derive(Clone)]
pub struct CBProExtClient {
    endpoint: ServiceEndpoint,
    cache: TarpcEndpointCache<
        InstrumentedCBProExtClient,
        CBProExtServiceRequest,
        CBProExtServiceResponse,
    >,
}

impl CBProExtClient {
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
            .map_err(|error| CoreError::Tls(error.to_string()))?;
        let cache = TarpcEndpointCache::new(
            "CBPro-Ext",
            mazbri_core::ServiceName::CbproExt.as_str(),
            tls_connector,
            Duration::from_secs(client_ttl_secs.max(1)),
        );
        Ok(Self { endpoint, cache })
    }

    fn rpc_context(&self) -> tarpc::context::Context {
        let mut ctx = tarpc::context::current();
        ctx.deadline = Instant::now() + self.endpoint.timeout().max(Duration::from_millis(50));
        ctx
    }

    /// One reconnect attempt after transient RPC / timeout errors within a single timeout budget.
    async fn call_rpc_once_with_reconnect<T, F, Fut>(
        &self,
        op: F,
    ) -> Result<Result<T, tarpc::client::RpcError>, CoreError>
    where
        F: Fn(InstrumentedCBProExtClient) -> Fut + Clone,
        Fut: std::future::Future<Output = Result<T, tarpc::client::RpcError>>,
    {
        let total_timeout = self
            .endpoint
            .timeout()
            .max(std::time::Duration::from_millis(1));
        let url = self.endpoint.url();
        let active_created_at = parking_lot::Mutex::new(None::<Instant>);
        let fut = async {
            let (client, created_at) = self.cache.get_with_created_at(url).await?;
            *active_created_at.lock() = Some(created_at);
            let op_clone = op.clone();
            match op_clone(client).await {
                Ok(v) => Ok(Ok(v)),
                Err(e) if e.is_transient() => {
                    warn!(
                        error = %e,
                        "Transient CBPro-Ext RPC error, evicting matching client and retrying once"
                    );
                    self.cache.evict_if_created_at(url, created_at);
                    let (client, next_created_at) = self.cache.get_with_created_at(url).await?;
                    *active_created_at.lock() = Some(next_created_at);
                    let res = op(client).await;
                    if let Err(ref retry_err) = res
                        && retry_err.is_transient()
                    {
                        self.cache.evict_if_created_at(url, next_created_at);
                    }
                    Ok(res)
                }
                Err(e) => Ok(Err(e)),
            }
        };
        if let Ok(res) = tokio::time::timeout(total_timeout, fut).await {
            res
        } else {
            self.cache.record_backoff(url);
            if let Some(created_at) = *active_created_at.lock() {
                self.cache.evict_if_created_at(url, created_at);
            }
            Err(CoreError::Network(format!(
                "cbpro-ext timeout after {} ms",
                total_timeout.as_millis()
            )))
        }
    }

    pub async fn get_runtime_decision(
        &self,
        request: RuntimeDecisionRequest,
    ) -> RuntimeDecisionResponse {
        match self
            .call_rpc_once_with_reconnect(|client| {
                let request = request.clone();
                let ctx = self.rpc_context();
                async move { client.get_runtime_decision(ctx, request).await }
            })
            .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => RuntimeDecisionResponse {
                available: false,
                decision: None,
                error: Some(RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
            Err(error) => RuntimeDecisionResponse {
                available: false,
                decision: None,
                error: Some(RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
        }
    }

    pub async fn record_observation(&self, request: ObservationRequest) -> ObservationResponse {
        match self
            .call_rpc_once_with_reconnect(|client| {
                let request = request.clone();
                let ctx = self.rpc_context();
                async move { client.record_observation(ctx, request).await }
            })
            .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => ObservationResponse {
                success: false,
                error: Some(RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
            Err(error) => ObservationResponse {
                success: false,
                error: Some(RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
        }
    }

    pub async fn record_observations(&self, requests: Vec<ObservationRequest>) {
        for request in requests {
            let _ = self.record_observation(request).await;
        }
    }
}
