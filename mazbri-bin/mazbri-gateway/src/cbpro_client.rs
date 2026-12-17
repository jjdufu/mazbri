use crate::config::ServiceEndpoint;
use mazbri_core::metrics::RpcMetricsChannel;
use mazbri_core::{CoreError, DEFAULT_RETRY_CONFIG, IsTransient, RetryConfig};
use mazbri_rpc::{
    CBProServiceClient, CBProServiceRequest, CBProServiceResponse, FallbackRequest,
    FallbackResponse, FallbackSource, RpcError, SnapshotLookupRequest, SnapshotLookupResponse,
    SnapshotPayload, StoreRequest, StoreResponse,
};

type InstrumentedCBProClient =
    CBProServiceClient<RpcMetricsChannel<CBProServiceRequest, CBProServiceResponse>>;
use parking_lot::Mutex as SyncMutex;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

const CONNECT_FAILURE_BACKOFF: Duration = Duration::from_secs(1);

/// Cached tarpc client with creation time for TTL eviction.
struct CachedClient {
    client: InstrumentedCBProClient,
    created_at: Instant,
}

/// Gateway-side `CBPro` RPC client.
///
/// Holds at most one live tarpc channel. On transient transport errors
/// (`Shutdown` / `Send` / `Channel` / deadline) the cached client is dropped and
/// the next attempt reconnects — otherwise a dead channel would stick until
/// process restart.
#[derive(Clone)]
pub struct CBProClient {
    endpoint: ServiceEndpoint,
    client: Arc<RwLock<Option<CachedClient>>>,
    connect_lock: Arc<tokio::sync::Mutex<()>>,
    connect_backoff_until: Arc<SyncMutex<Option<Instant>>>,
    tls_connector: mazbri_tls::TlsConnector,
    client_ttl: Duration,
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
        Ok(Self {
            endpoint,
            client: Arc::new(RwLock::new(None)),
            connect_lock: Arc::new(tokio::sync::Mutex::new(())),
            connect_backoff_until: Arc::new(SyncMutex::new(None)),
            tls_connector,
            client_ttl: Duration::from_secs(client_ttl_secs.max(1)),
        })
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

    async fn invalidate_client(&self) {
        let mut guard = self.client.write().await;
        if guard.take().is_some() {
            debug!(
                url = %self.endpoint.url(),
                "Invalidated cached CBPro tarpc client"
            );
        }
    }

    async fn get_client(&self) -> Result<InstrumentedCBProClient, CoreError> {
        {
            let guard = self.client.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.created_at.elapsed() < self.client_ttl
            {
                debug!(url = %self.endpoint.url(), "Using cached CBPro client");
                return Ok(cached.client.clone());
            }
        }

        if let Some(until) = *self.connect_backoff_until.lock()
            && Instant::now() < until
        {
            return Err(CoreError::Network(
                "CBPro client in short reconnect backoff".to_string(),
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
                "CBPro client in short reconnect backoff".to_string(),
            ));
        }

        debug!(url = %self.endpoint.url(), "Creating new CBPro client (mTLS)");
        let connect_res: Result<(mazbri_tls::ConnectTarget, InstrumentedCBProClient), CoreError> =
            async {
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
                .map_err(|e| CoreError::Tls(e.to_string()))?;
                let new_client: InstrumentedCBProClient = mazbri_core::metrics::spawn_rpc_client(
                    tarpc::client::Config::default(),
                    transport,
                    mazbri_core::ServiceName::Gateway.as_str(),
                    mazbri_core::ServiceName::Cbpro.as_str(),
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
            "CBPro tarpc client connected (mTLS)"
        );
        Ok(new_client)
    }

    /// Run an RPC, reconnecting on transient transport failures.
    ///
    /// Unlike `retry_rpc` alone, each retry after a transient error drops the
    /// cached channel so `get_client` builds a fresh connection.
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
        let mut attempt: u32 = 0;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(tarpc::client::RpcError::Shutdown);
            };
            let client = match tokio::time::timeout(remaining, self.get_client()).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    if attempt < config.max_retries {
                        let cap =
                            config.initial_delay_ms * u64::from(config.multiplier).pow(attempt);
                        let delay_ms = cap;
                        warn!(
                            attempt = attempt + 1,
                            max_retries = config.max_retries,
                            delay_ms,
                            error = %e,
                            "CBPro connect failed, retrying after invalidate"
                        );
                        self.invalidate_client().await;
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
                    *self.connect_backoff_until.lock() =
                        Some(Instant::now() + CONNECT_FAILURE_BACKOFF);
                    return Err(tarpc::client::RpcError::Shutdown);
                }
            };

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(tarpc::client::RpcError::Shutdown);
            };
            match tokio::time::timeout(remaining, op(client)).await {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(e)) if e.is_transient() && attempt < config.max_retries => {
                    let cap = config.initial_delay_ms * u64::from(config.multiplier).pow(attempt);
                    let delay_ms = cap;
                    warn!(
                        attempt = attempt + 1,
                        max_retries = config.max_retries,
                        delay_ms,
                        error = %e,
                        "Transient CBPro RPC error, invalidating client and retrying"
                    );
                    self.invalidate_client().await;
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
                        self.invalidate_client().await;
                    }
                    return Err(e);
                }
                Err(_) => {
                    self.invalidate_client().await;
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
