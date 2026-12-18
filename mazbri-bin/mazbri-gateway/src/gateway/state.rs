pub use super::validation::GatewayRequest;
use crate::cbpro_client::CBProClient;
use crate::cbpro_ext_client::CBProExtClient;
use crate::config::ChannelRateLimitConfig;
use crate::config::ServiceEndpoint;
use crate::crypto::TenantCryptoState;
use crate::http2_upstream_client::UpstreamHttp2ClientPool;
use crate::ratelimit::{BandwidthPrepaid, ChannelRateLimitEngine, LocalRateLimitEngine};
use crate::route_source::GatewayRouteEngine;
use crate::tarpc_client::TarpcClientPool;
use mazbri_core::CircuitBreaker;
use mazbri_payload_vault::{KeyringProvider, PayloadVaultStore};
use mazbri_product::ProductService;
use mazbri_rpc::{ObservationRequest, RuntimeDecision};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct GatewayHttpPath(pub String);

/// 本地阶段微秒计时写入 `OTel` 根 Span 的最小耗时阈值（1 ms），过滤常态 1–3 µs 低信息量属性噪音。
pub(crate) const LOCAL_SPAN_TIMING_MIN_US: u64 = 1_000;

#[derive(Debug, Clone)]
pub struct GatewayRequestTiming {
    pub started_at: Instant,
    /// Time spent reading client HTTP request body bytes from the socket (`client_body_read_us`).
    pub client_body_read_us: u64,
    pub ratelimit_us: u64,
    pub profile_lookup_us: u64,
    pub nonce_check_us: u64,
    pub balance_check_us: u64,
    pub product_detail_lookup_us: u64,
    /// Pure upstream wire time from bypass / ledger (`upstream_wire_us`); 0 on cache hit.
    pub upstream_us: u64,
    pub post_response_us: u64,
    pub cache_lookup_us: u64,
    pub route_match_us: u64,
    pub billing_enqueue_us: u64,
    /// Simulated latency injected during `CBPro` `cost_saving` direct serving (deducted from `internal_us`).
    pub cbpro_sim_delay_us: u64,
    /// Populated by ratelimit middleware for egress bandwidth settle + usage bytes.
    pub bandwidth_prepaid: Option<BandwidthPrepaid>,
}
impl GatewayRequestTiming {
    #[must_use]
    pub fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            client_body_read_us: 0,
            ratelimit_us: 0,
            profile_lookup_us: 0,
            nonce_check_us: 0,
            balance_check_us: 0,
            product_detail_lookup_us: 0,
            upstream_us: 0,
            post_response_us: 0,
            cache_lookup_us: 0,
            route_match_us: 0,
            billing_enqueue_us: 0,
            cbpro_sim_delay_us: 0,
            bandwidth_prepaid: None,
        }
    }

    /// Total non-overlapping dependency wait microseconds recorded before upstream dispatch.
    #[must_use]
    pub const fn dependency_wait_us(&self) -> u64 {
        self.ratelimit_us
            .saturating_add(self.profile_lookup_us)
            .saturating_add(self.nonce_check_us)
            .saturating_add(self.balance_check_us)
            .saturating_add(self.product_detail_lookup_us)
            .saturating_add(self.cache_lookup_us)
    }
}
pub struct ProxyStateInit<'a> {
    pub service_name: String,
    pub product_service: Arc<ProductService>,
    pub tarpc_pool: TarpcClientPool,
    pub upstream_http2_pool: UpstreamHttp2ClientPool,
    pub circuit_breaker_config: crate::config::CircuitBreakerCacheConfig,
    pub ratelimit_endpoint: ServiceEndpoint,
    pub channel_rate_limit: ChannelRateLimitConfig,
    pub cbpro_client: Option<CBProClient>,
    pub cbpro_ext_client: Option<CBProExtClient>,
    pub route_engine: Arc<arc_swap::ArcSwap<GatewayRouteEngine>>,
    pub db: Arc<PgPool>,
    pub redis: mazbri_core::redis::RedisClient,
    pub cert_service_url: &'a str,
    pub cert_service_token: String,
    pub services_config: crate::config::ServicesConfig,
    pub payload_files: Option<crate::config::PayloadFilesConfig>,
    pub payload_vault: Option<Arc<dyn PayloadVaultStore>>,
    pub payload_archive: Option<super::payload_archive::PayloadArchiveProducer>,
}
#[derive(Clone)]
pub struct ProxyState {
    pub service_name: Arc<str>,
    pub product_service: Arc<ProductService>,
    pub circuit_breakers: moka::sync::Cache<Arc<str>, Arc<CircuitBreaker>>,
    pub circuit_breaker_config: crate::config::CircuitBreakerCacheConfig,
    pub tarpc_pool: TarpcClientPool,
    pub upstream_http2_pool: UpstreamHttp2ClientPool,
    pub ratelimit_endpoint: ServiceEndpoint,
    pub cbpro_client: Option<CBProClient>,
    pub cbpro_ext_client: Option<CBProExtClient>,
    pub cbpro_runtime_decision_cache: moka::sync::Cache<String, RuntimeDecision>,
    pub cbpro_observation_tx: Option<tokio::sync::mpsc::Sender<ObservationRequest>>,
    pub route_engine: Arc<arc_swap::ArcSwap<GatewayRouteEngine>>,
    pub db: Arc<PgPool>,
    pub redis: mazbri_core::redis::RedisClient,
    pub idempotency: super::idempotency::IdempotencyManager,
    pub local_ratelimiter: Arc<LocalRateLimitEngine>,
    pub channel_ratelimiter: Arc<ChannelRateLimitEngine>,
    pub crypto_state: TenantCryptoState,
    pub keyring_provider: KeyringProvider,
    pub payload_vault: Option<Arc<dyn PayloadVaultStore>>,
    pub payload_archive: Option<super::payload_archive::PayloadArchiveProducer>,
    pub singleflight: super::singleflight::SingleflightCoordinator,
    pub pdf_download_semaphore: Arc<tokio::sync::Semaphore>,
    pub payload_files: Option<crate::config::PayloadFilesConfig>,
    pub services_config: crate::config::ServicesConfig,
    pub fallback_store_semaphore: Arc<tokio::sync::Semaphore>,
    pub cache_populate_semaphore: Arc<tokio::sync::Semaphore>,
    pub access_log_tx: Option<super::access_log::GatewayLogSender>,
}
impl ProxyState {
    pub fn enqueue_access_log(&self, snapshot: super::access_log::GatewayAccessLogSnapshot) {
        super::access_log::enqueue_gateway_log_snapshot(self.access_log_tx.as_ref(), snapshot);
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn new(init: ProxyStateInit<'_>) -> anyhow::Result<Self> {
        let service_name = init.service_name;
        let circuit_breakers = moka::sync::Cache::builder()
            .max_capacity(init.circuit_breaker_config.max_cache_size as u64)
            .time_to_idle(std::time::Duration::from_secs(600))
            .build();
        let cbpro_runtime_decision_cache = moka::sync::Cache::builder()
            .max_capacity(10_000)
            .time_to_live(std::time::Duration::from_secs(3))
            .build();
        let redis = init.redis;
        let crypto_state = TenantCryptoState::new(
            init.db.clone(),
            redis.clone(),
            init.cert_service_url,
            init.cert_service_token,
        )?;
        let idempotency =
            super::idempotency::IdempotencyManager::new(redis.clone(), crypto_state.clone());
        let (cbpro_observation_tx, cbpro_observation_rx) = if init.cbpro_ext_client.is_some() {
            let (tx, rx) = tokio::sync::mpsc::channel(1024);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let local_ratelimiter = Arc::new(LocalRateLimitEngine::new(service_name.clone()));
        let channel_ratelimiter = Arc::new(ChannelRateLimitEngine::new(init.channel_rate_limit));
        let keyring_provider = crypto_state.keyring_provider().clone();
        let singleflight = super::singleflight::SingleflightCoordinator::new(redis.clone());
        let pdf_concurrency = init
            .payload_files
            .as_ref()
            .map_or(8, |cfg| cfg.max_concurrent_pdf_downloads.max(1));
        let state = Self {
            service_name: service_name.into(),
            product_service: init.product_service,
            circuit_breakers,
            circuit_breaker_config: init.circuit_breaker_config,
            tarpc_pool: init.tarpc_pool,
            upstream_http2_pool: init.upstream_http2_pool,
            ratelimit_endpoint: init.ratelimit_endpoint,
            cbpro_client: init.cbpro_client,
            cbpro_ext_client: init.cbpro_ext_client,
            cbpro_runtime_decision_cache,
            cbpro_observation_tx,
            route_engine: init.route_engine,
            db: init.db,
            redis,
            idempotency,
            local_ratelimiter,
            channel_ratelimiter,
            crypto_state,
            keyring_provider,
            payload_vault: init.payload_vault,
            payload_archive: init.payload_archive,
            singleflight,
            pdf_download_semaphore: Arc::new(tokio::sync::Semaphore::new(pdf_concurrency)),
            payload_files: init.payload_files,
            services_config: init.services_config,
            fallback_store_semaphore: Arc::new(tokio::sync::Semaphore::new(64)),
            cache_populate_semaphore: Arc::new(tokio::sync::Semaphore::new(64)),
            access_log_tx: super::access_log::spawn_gateway_log_worker(),
        };
        spawn_l1_invalidation_listener(&state);
        if let Err(error) = state.crypto_state.warm_start().await {
            tracing::warn!(error = %error, "Gateway tenant crypto warmup failed");
        } else {
            tracing::info!("Gateway tenant crypto warmup completed");
        }
        let _crypto_bg_tasks = state.crypto_state.spawn_background_tasks();
        state
            .local_ratelimiter
            .clone()
            .warm_start(&state.tarpc_pool, &state.ratelimit_endpoint)
            .await;
        let _bg_tasks = state
            .local_ratelimiter
            .clone()
            .spawn_background_tasks(&state.tarpc_pool.clone(), &state.ratelimit_endpoint.clone());
        let _channel_rl_janitor = state.channel_ratelimiter.clone().spawn_background_tasks();
        if let (Some(client), Some(rx)) = (state.cbpro_ext_client.clone(), cbpro_observation_rx) {
            spawn_cbpro_observation_flusher(client, rx);
        }
        Ok(state)
    }
}

fn should_trigger_cache_config_refresh(payload: &str) -> bool {
    let trimmed = payload.trim();
    if trimmed.starts_with("__del__:") || trimmed == "__shared__" {
        return false;
    }
    trimmed == "*" || trimmed.is_empty() || Uuid::parse_str(trimmed).is_ok()
}

fn apply_l1_invalidation_payload(product_service: &ProductService, payload: &str) -> bool {
    if should_trigger_cache_config_refresh(payload) {
        let _ = product_service.trigger_cache_config_refresh();
        return true;
    }
    false
}

fn spawn_l1_invalidation_listener(state: &ProxyState) {
    let inv_channel = state.redis.cache_l1_invalidation_channel();
    let product_service = Arc::clone(&state.product_service);
    drop(state.redis.spawn_pubsub_listener(
        inv_channel,
        "gateway-cache-l1-inv",
        move |payload: String| {
            let _ = apply_l1_invalidation_payload(&product_service, &payload);
        },
    ));
}

fn spawn_cbpro_observation_flusher(
    client: CBProExtClient,
    mut rx: tokio::sync::mpsc::Receiver<ObservationRequest>,
) {
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(32);
        loop {
            let Some(first) = rx.recv().await else {
                break;
            };
            batch.push(first);
            while batch.len() < 32 {
                match rx.try_recv() {
                    Ok(next) => batch.push(next),
                    Err(
                        tokio::sync::mpsc::error::TryRecvError::Empty
                        | tokio::sync::mpsc::error::TryRecvError::Disconnected,
                    ) => break,
                }
            }
            let observations = std::mem::take(&mut batch);
            client.record_observations(observations).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_product::ProductConfig;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    async fn l1_invalidation_payload_ignores_response_cache_events_and_triggers_for_config_updates()
    {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/mazbri_platform")
            .expect("lazy pool");
        let product_service = ProductService::new(pool, ProductConfig::default(), None);
        let tenant_id = Uuid::now_v7();

        assert!(
            !apply_l1_invalidation_payload(
                &product_service,
                &format!("__del__:{tenant_id}:resp_key_1")
            ),
            "__del__ response cache eviction must not trigger cache_configs refresh"
        );
        assert!(
            !apply_l1_invalidation_payload(&product_service, "__shared__"),
            "__shared__ response cache broadcast must not trigger cache_configs refresh"
        );
        assert!(
            !apply_l1_invalidation_payload(&product_service, "not-a-uuid"),
            "malformed payload must not trigger cache_configs refresh"
        );

        assert!(apply_l1_invalidation_payload(
            &product_service,
            &tenant_id.to_string()
        ));
        assert!(apply_l1_invalidation_payload(&product_service, "*"));
        assert!(apply_l1_invalidation_payload(&product_service, ""));
        assert!(apply_l1_invalidation_payload(&product_service, "   "));
    }
}
