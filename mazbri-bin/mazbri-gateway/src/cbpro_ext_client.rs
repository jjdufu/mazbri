use crate::config::ServiceEndpoint;
use mazbri_core::metrics::RpcMetricsChannel;
use mazbri_core::{CoreError, IsTransient};
use mazbri_rpc::{
    CBProExtServiceClient, CBProExtServiceRequest, CBProExtServiceResponse, ObservationRequest,
    ObservationResponse, RpcError, RuntimeDecisionRequest, RuntimeDecisionResponse,
};

type InstrumentedCBProExtClient =
    CBProExtServiceClient<RpcMetricsChannel<CBProExtServiceRequest, CBProExtServiceResponse>>;
use parking_lot::Mutex as SyncMutex;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

const CONNECT_FAILURE_BACKOFF: Duration = Duration::from_secs(1);

struct CachedClient {
    client: InstrumentedCBProExtClient,
    created_at: Instant,
}

/// Gateway-side CBPro-Ext RPC client with TTL + reconnect-on-transient-failure.
#[derive(Clone)]
pub struct CBProExtClient {
    endpoint: ServiceEndpoint,
    client: Arc<RwLock<Option<CachedClient>>>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    connect_backoff_until: Arc<SyncMutex<Option<Instant>>>,
    tls_connector: mazbri_tls::TlsConnector,
    client_ttl: Duration,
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
        Ok(Self {
            endpoint,
            client: Arc::new(RwLock::new(None)),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            connect_backoff_until: Arc::new(SyncMutex::new(None)),
            tls_connector,
            client_ttl: Duration::from_secs(client_ttl_secs.max(1)),
        })
    }

    fn rpc_context(&self) -> tarpc::context::Context {
        let mut ctx = tarpc::context::current();
        ctx.deadline = Instant::now() + self.endpoint.timeout().max(Duration::from_millis(50));
        ctx
    }

    async fn invalidate_client(&self) {
        let mut guard = self.client.write().await;
        if guard.take().is_some() {
            debug!(
                url = %self.endpoint.url(),
                "Invalidated cached CBPro-Ext tarpc client"
            );
        }
    }

    async fn get_client(&self) -> Result<InstrumentedCBProExtClient, CoreError> {
        {
            let guard = self.client.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.created_at.elapsed() < self.client_ttl
            {
                debug!(url = %self.endpoint.url(), "Using cached CBPro-Ext client");
                return Ok(cached.client.clone());
            }
        }
        if let Some(until) = *self.connect_backoff_until.lock()
            && Instant::now() < until
        {
            return Err(CoreError::Network(
                "CBPro-Ext client in short reconnect backoff".to_string(),
            ));
        }
        let _connect_guard = self.connect_lock.lock().await;
        {
            let guard = self.client.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.created_at.elapsed() < self.client_ttl
            {
                return Ok(cached.client.clone());
            }
        }
        if let Some(until) = *self.connect_backoff_until.lock()
            && Instant::now() < until
        {
            return Err(CoreError::Network(
                "CBPro-Ext client in short reconnect backoff".to_string(),
            ));
        }

        debug!(url = %self.endpoint.url(), "Creating new CBPro-Ext client (mTLS)");
        let connect_res: Result<
            (mazbri_tls::ConnectTarget, InstrumentedCBProExtClient),
            CoreError,
        > = async {
            let target = mazbri_tls::resolve_connect_target(self.endpoint.url())
                .await
                .map_err(mazbri_tls::TlsError::into_core)?;
            let transport = mazbri_tls::tls_connect_with_server_name(
                target.socket_addr,
                self.tls_connector.clone(),
                target.server_name.as_deref(),
                tarpc::tokio_serde::formats::Bincode::default(),
            )
            .await
            .map_err(|error| CoreError::Tls(error.to_string()))?;
            let new_client: InstrumentedCBProExtClient = mazbri_core::metrics::spawn_rpc_client(
                tarpc::client::Config::default(),
                transport,
                mazbri_core::ServiceName::Gateway.as_str(),
                mazbri_core::ServiceName::CbproExt.as_str(),
            );
            Ok((target, new_client))
        }
        .await;
        let (target, new_client) = match connect_res {
            Ok(pair) => {
                *self.connect_backoff_until.lock() = None;
                pair
            }
            Err(err) => {
                *self.connect_backoff_until.lock() = Some(Instant::now() + CONNECT_FAILURE_BACKOFF);
                return Err(err);
            }
        };
        {
            let mut guard = self.client.write().await;
            *guard = Some(CachedClient {
                client: new_client.clone(),
                created_at: Instant::now(),
            });
        }
        info!(
            url = %self.endpoint.url(),
            server_name = ?target.server_name,
            "CBPro-Ext tarpc client connected (mTLS)"
        );
        Ok(new_client)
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
        let fut = async {
            let client = self.get_client().await?;
            let op_clone = op.clone();
            match op_clone(client).await {
                Ok(v) => Ok(Ok(v)),
                Err(e) if e.is_transient() => {
                    warn!(
                        error = %e,
                        "Transient CBPro-Ext RPC error, invalidating client and retrying once"
                    );
                    self.invalidate_client().await;
                    let client = self.get_client().await?;
                    Ok(op(client).await)
                }
                Err(e) => Ok(Err(e)),
            }
        };
        if let Ok(res) = tokio::time::timeout(total_timeout, fut).await {
            res
        } else {
            *self.connect_backoff_until.lock() = Some(Instant::now() + CONNECT_FAILURE_BACKOFF);
            self.invalidate_client().await;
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
