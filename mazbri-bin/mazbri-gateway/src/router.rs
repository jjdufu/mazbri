use crate::auth::service::AuthServiceInit;
use crate::auth::{AuthService, AuthState, TenantStatusAndWhitelistCache};
use crate::balance_cache::{BalanceCacheConfig, BalancePrecheckCache, SharedBalancePrecheckCache};
use crate::cbpro_client::CBProClient;
use crate::cbpro_ext_client::CBProExtClient;
use crate::config::GatewayConfig;
use crate::gateway::disconnect::client_disconnect_middleware;
use crate::gateway::metrics::{GATEWAY_OVERLOAD_REJECT_TOTAL, GATEWAY_PANIC_TOTAL};
use crate::gateway::response::ProxyError;
use crate::gateway::{ProxyState, unified_gateway_handler};
use crate::health::{health_check, ready_check};
use crate::http2_upstream_client::UpstreamHttp2ClientPool;
use crate::service_health_cache::ServiceHealthState;
use crate::tarpc_client::TarpcClientPool;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use mazbri_admin::AdminState;
use mazbri_billing::{BillingMiddlewareState, BillingService, BillingServiceConfig};
use mazbri_callback::CallbackWorker;
use mazbri_core::TrustedProxyIpExtractor;
use mazbri_product::{ProductConfig, ProductService};
use mazbri_service::{error_handler_middleware, metrics_middleware, request_id_middleware};
use sqlx::PgPool;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::{
    compression::{
        CompressionLayer,
        predicate::{And, DefaultPredicate, NotForContentType, Predicate},
    },
    cors::{AllowOrigin, CorsLayer},
};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceFailureMode {
    FailOpen,
    FailClosed,
}

impl BalanceFailureMode {
    #[must_use]
    pub const fn from_fail_open(fail_open: bool) -> Self {
        if fail_open {
            Self::FailOpen
        } else {
            Self::FailClosed
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub proxy_state: ProxyState,
    pub auth_state: AuthState,
    pub auth_service: Arc<AuthService>,
    pub tenant_security: TenantStatusAndWhitelistCache,
    pub ip_extractor: Arc<TrustedProxyIpExtractor>,
    pub billing_state: Option<BillingMiddlewareState>,
    /// 是否使用独立的 `billing_database` 连接池（用于 `/ready` 避免重复探活主库）。
    pub billing_db_independent: bool,
    /// 计费余额预检总开关（`!config.billing.enabled` 或计费库不可用时强制 `false`）。
    pub balance_check_enabled: bool,
    /// 计费用量扣费事件投递总开关（`!config.billing.enabled` 或计费库不可用时强制 `false`）。
    pub usage_record_enabled: bool,
    /// 余额预检 L1+L2 缓存（可选）
    pub balance_cache: Option<SharedBalancePrecheckCache>,
    /// Balance precheck hard timeout (ms). Never block proxy for tens of seconds.
    pub balance_check_timeout_ms: u64,
    /// On precheck infra failure: allow request or return 503.
    pub balance_check_failure_mode: BalanceFailureMode,
    pub service_health_cache: Option<crate::service_health_cache::ServiceHealthCache>,
    pub admin_state: Option<Arc<AdminState>>,
    /// L1: synchronous Redpanda producer for usage events (None = outbox path).
    pub usage_event_producer: Option<Arc<mazbri_billing::UsageEventProducer>>,
}
pub struct RouterInit<'a> {
    pub service_name: String,
    pub config: GatewayConfig,
    pub db: Arc<PgPool>,
    pub tls_ca_cert: String,
    pub client_cert: mazbri_tls::ManagedCertificate,
    pub cert_handle: mazbri_tls::ManagedCertHandle,
    pub tls_config: &'a mazbri_tls::TlsConfig,
    pub jwt_secret: String,
    pub admin_state: Option<Arc<AdminState>>,
    pub service_health_cache: Option<crate::service_health_cache::ServiceHealthCache>,
    pub shutdown_rx: tokio::sync::watch::Receiver<bool>,
}
/// Owns the dedicated OS thread running `CallbackWorker` on its own 2-worker Tokio Runtime.
pub struct CallbackWorkerRuntimeHandle {
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl CallbackWorkerRuntimeHandle {
    /// Joins the isolated callback worker thread within `timeout`.
    /// The callback DB pool is closed inside `callback-rt` before thread exit.
    pub async fn join_with_timeout(mut self, timeout: Duration) {
        let Some(handle) = self.join_handle.take() else {
            return;
        };
        let join_fut = tokio::task::spawn_blocking(move || handle.join());
        match tokio::time::timeout(timeout, join_fut).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!("Isolated callback worker runtime shut down cleanly");
            }
            Ok(Ok(Err(_panic))) => {
                tracing::warn!("Isolated callback worker thread panicked during shutdown");
            }
            Ok(Err(join_err)) => {
                tracing::warn!(
                    error = %join_err,
                    "Failed to join blocking wait task for callback worker thread"
                );
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = timeout.as_secs(),
                    "Isolated callback worker runtime did not exit within shutdown budget; detaching"
                );
            }
        }
    }
}

/// Runtime handles returned by [`create_router`] for coordinated graceful shutdown.
pub struct GatewayRuntimeHandles {
    pub callback_worker: CallbackWorkerRuntimeHandle,
    pub balance_cache: Option<SharedBalancePrecheckCache>,
    pub payload_archive_worker:
        Option<crate::gateway::payload_archive::PayloadArchiveWorkerHandle>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_router(
    init: RouterInit<'_>,
) -> anyhow::Result<(Router, GatewayRuntimeHandles)> {
    let config = init.config.clone();
    let cors_layer = build_cors_layer(&config.cors);
    let max_connections = config.server.max_connections.max(1) as usize;
    let concurrency_limit = Arc::new(Semaphore::new(max_connections));
    let compression_layer = compression_layer_for(&config, max_connections);
    let base_middleware = ServiceBuilder::new()
        .layer(mazbri_service::http_trace_layer())
        .layer(axum::middleware::from_fn(error_handler_middleware))
        .layer(axum::middleware::from_fn(normalize_limit_errors_middleware))
        .layer(axum::middleware::from_fn(metrics_middleware))
        .layer(axum::middleware::from_fn(request_id_middleware))
        .layer(axum::middleware::from_fn(client_disconnect_middleware))
        .layer(axum::middleware::from_fn_with_state(
            concurrency_limit,
            concurrency_limit_middleware,
        ))
        .layer(RequestBodyLimitLayer::new(
            crate::gateway::validation::MAX_BODY_SIZE,
        ))
        .layer(cors_layer)
        .layer(compression_layer);
    let (app_state, callback_worker, payload_archive_worker) =
        Box::pin(build_app_state(init)).await?;
    let balance_cache = app_state.balance_cache.clone();
    let public_routes = build_public_routes();
    let protected_routes = build_protected_routes(&app_state, &config);
    let router = Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .layer(base_middleware);
    Ok((
        isolate_request_panics(router).with_state(app_state),
        GatewayRuntimeHandles {
            callback_worker,
            balance_cache,
            payload_archive_worker,
        },
    ))
}

type VaultAndArchiveInit = (
    Option<Arc<dyn mazbri_payload_vault::PayloadVaultStore>>,
    Option<crate::gateway::payload_archive::PayloadArchiveProducer>,
    Option<crate::gateway::payload_archive::PayloadArchiveWorkerHandle>,
);

fn init_payload_vault_and_archive(config: &GatewayConfig) -> anyhow::Result<VaultAndArchiveInit> {
    let payload_vault: Option<Arc<dyn mazbri_payload_vault::PayloadVaultStore>> =
        if let Some(ref vault_cfg) = config.payload_vault {
            Some(Arc::new(
                mazbri_payload_vault::S3VaultStore::new(vault_cfg.clone())
                    .map_err(|e| anyhow::anyhow!("Failed to initialize PayloadVaultStore: {e}"))?,
            ))
        } else {
            None
        };
    let (payload_archive, payload_archive_worker) =
        if let Some(ref archive_cfg) = config.payload_archive {
            let (producer, handle) =
                crate::gateway::payload_archive::PayloadArchiveProducer::spawn(
                    archive_cfg.clone(),
                );
            (Some(producer), Some(handle))
        } else {
            (None, None)
        };
    Ok((payload_vault, payload_archive, payload_archive_worker))
}

async fn build_app_state(
    init: RouterInit<'_>,
) -> anyhow::Result<(
    AppState,
    CallbackWorkerRuntimeHandle,
    Option<crate::gateway::payload_archive::PayloadArchiveWorkerHandle>,
)> {
    let RouterInit {
        service_name,
        config,
        db,
        tls_ca_cert,
        client_cert,
        cert_handle,
        tls_config,
        jwt_secret,
        admin_state,
        service_health_cache,
        shutdown_rx,
    } = init;
    let ip_extractor = Arc::new(
        TrustedProxyIpExtractor::parse(&config.server.trusted_proxies)
            .map_err(|err| anyhow::anyhow!("Invalid server.trusted_proxies: {err}"))?,
    );
    let redis = mazbri_core::redis::RedisClient::connect_with_config(&config.redis)
        .await
        .map_err(|error| anyhow::anyhow!("Failed to connect to Redis: {error}"))?;
    let product_service =
        init_product_service(&db, config.product_cache, config.cache_database.as_ref()).await?;
    let (tarpc_pool, upstream_http2_pool) = init_client_pools(
        &config,
        &tls_ca_cert,
        &client_cert,
        &cert_handle,
        tls_config,
    )?;
    let route_engine =
        load_routes_and_warmup(&db, &tarpc_pool, &upstream_http2_pool, &config).await?;
    let route_engine = Arc::new(arc_swap::ArcSwap::new(Arc::new(route_engine)));
    let (payload_vault, payload_archive, payload_archive_worker) =
        init_payload_vault_and_archive(&config)?;
    let proxy_state = ProxyState::new(crate::gateway::ProxyStateInit {
        service_name,
        product_service,
        tarpc_pool: tarpc_pool.clone(),
        upstream_http2_pool: upstream_http2_pool.clone(),
        circuit_breaker_config: config.circuit_breaker.clone(),
        ratelimit_endpoint: config.services.ratelimit.clone(),
        channel_rate_limit: config.channel_rate_limit.clone(),
        cbpro_client: init_cbpro_client(&config, &cert_handle, tls_config),
        cbpro_ext_client: init_cbpro_ext_client(&config, &cert_handle, tls_config),
        route_engine: route_engine.clone(),
        db: db.clone(),
        redis: redis.clone(),
        cert_service_url: &tls_config.cert_service_url,
        cert_service_token: tls_config.cert_service_token.clone(),
        services_config: config.services.clone(),
        payload_files: config.payload_files.clone(),
        payload_vault,
        payload_archive,
    })
    .await?;
    if let Some(cache) = service_health_cache.clone() {
        spawn_ratelimit_health_monitor(
            cache,
            proxy_state.tarpc_pool.clone(),
            config.services.ratelimit.clone(),
        );
    }
    warmup_callback_subscription_snapshot(&db, shutdown_rx.clone()).await;
    let callback_worker = spawn_background_workers(
        &config,
        &db,
        &route_engine,
        admin_state.as_ref(),
        &proxy_state,
        shutdown_rx.clone(),
    )?;
    let (auth_state, auth_service, tenant_security) =
        init_auth(&config, &db, jwt_secret, tarpc_pool, shutdown_rx.clone()).await;
    let billing_runtime = build_billing_runtime(&config, &db, &redis, shutdown_rx).await?;
    let state = AppState {
        proxy_state,
        auth_state,
        auth_service,
        tenant_security,
        ip_extractor,
        billing_state: billing_runtime.billing_state,
        billing_db_independent: billing_runtime.billing_db_independent,
        balance_check_enabled: billing_runtime.balance_check_enabled,
        usage_record_enabled: billing_runtime.usage_record_enabled,
        balance_cache: billing_runtime.balance_cache,
        balance_check_timeout_ms: config.billing.balance_check.timeout_ms.max(50),
        balance_check_failure_mode: BalanceFailureMode::from_fail_open(
            config.billing.balance_check.fail_open,
        ),
        service_health_cache,
        admin_state,
        usage_event_producer: billing_runtime.usage_event_producer,
    };
    Ok((state, callback_worker, payload_archive_worker))
}

struct BillingRuntimeInit {
    billing_state: Option<BillingMiddlewareState>,
    billing_db_independent: bool,
    balance_check_enabled: bool,
    usage_record_enabled: bool,
    balance_cache: Option<SharedBalancePrecheckCache>,
    usage_event_producer: Option<Arc<mazbri_billing::UsageEventProducer>>,
}

async fn build_billing_runtime(
    config: &GatewayConfig,
    db: &Arc<PgPool>,
    redis: &mazbri_core::redis::RedisClient,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<BillingRuntimeInit> {
    let (billing_state, billing_db_independent) = create_billing_state(config, db).await?;
    let billing_active = config.billing.enabled && billing_state.is_some();
    let balance_check_enabled = billing_active && config.billing.balance_check.enabled;
    let usage_record_enabled = billing_active && config.billing.usage_record_enabled;
    let balance_cache = build_balance_cache(config, redis, billing_state.as_ref(), shutdown_rx);
    let usage_event_producer = if usage_record_enabled {
        build_usage_event_producer(config, billing_state.as_ref()).await
    } else {
        None
    };
    Ok(BillingRuntimeInit {
        billing_state,
        billing_db_independent,
        balance_check_enabled,
        usage_record_enabled,
        balance_cache,
        usage_event_producer,
    })
}
/// 请求级 panic 隔离（最外层）：`CatchPanicLayer` 把 panic 转成 500 JSON，
/// 其内侧紧邻的标记层把整条处理链声明为可恢复范围，使进程级 panic 策略放行 unwind。
/// 两层必须相邻且顺序固定；请求中再 `spawn` 出的后台任务不在此范围内，panic 仍致命。
fn isolate_request_panics<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(axum::middleware::from_fn(
            mazbri_core::panic_policy::recoverable_request_middleware,
        ))
        .layer(CatchPanicLayer::custom(handle_panic))
}
fn resolve_effective_cache_db_config(
    cfg: &mazbri_core::DatabaseConfig,
) -> mazbri_core::DatabaseConfig {
    let mut effective = cfg.clone();
    if effective.acquire_timeout_ms.is_none() && effective.acquire_timeout_secs.is_none() {
        effective.acquire_timeout_ms = Some(500);
    } else if effective.acquire_timeout() > Duration::from_secs(5) {
        tracing::warn!(
            acquire_timeout_ms = effective.acquire_timeout().as_millis(),
            "cache_database acquire timeout exceeds 5s; consider setting acquire_timeout_ms = 500"
        );
    }
    effective
}

fn build_cache_db_lazy_pool(
    cache_database: Option<&mazbri_core::DatabaseConfig>,
) -> anyhow::Result<Option<PgPool>> {
    let Some(cfg) = cache_database else {
        tracing::info!("No cache_database configured; response cache policy lookup stays disabled");
        return Ok(None);
    };
    let effective_cfg = resolve_effective_cache_db_config(cfg);
    let pool = mazbri_core::create_lazy_pool(&effective_cfg, None)?;
    tracing::info!(
        min_connections = effective_cfg.min_connections,
        max_connections = effective_cfg.max_connections,
        acquire_timeout_ms = effective_cfg.acquire_timeout().as_millis(),
        "Initialized lazy cache_database pool for response cache policy lookup"
    );
    Ok(Some((*pool).clone()))
}

fn apply_gateway_product_cache_defaults(mut product_config: ProductConfig) -> ProductConfig {
    product_config.stale_grace_secs.get_or_insert(30);
    product_config.lookup_wait_budget_ms.get_or_insert(400);
    product_config
}

async fn init_product_service(
    db: &PgPool,
    product_config: ProductConfig,
    cache_database: Option<&mazbri_core::DatabaseConfig>,
) -> anyhow::Result<Arc<ProductService>> {
    let cache_db = build_cache_db_lazy_pool(cache_database)?;
    let effective_product_config = apply_gateway_product_cache_defaults(product_config);
    let product_service = Arc::new(ProductService::new(
        db.clone(),
        effective_product_config,
        cache_db,
    ));
    if let Err(error) = product_service.warm_tenant_product_detail_cache().await {
        tracing::warn!(error = %error, "Product tenant detail cache warmup failed");
    }
    if cache_database.is_some() {
        let done = product_service.trigger_cache_config_refresh();
        if tokio::time::timeout(Duration::from_millis(800), done.notified())
            .await
            .is_err()
        {
            tracing::warn!(
                "Initial cache_configs active snapshot warmup exceeded 800ms budget; continuing startup while background load completes"
            );
        } else {
            tracing::info!("Initial cache_configs active snapshot warmup completed");
        }
    }
    Ok(product_service)
}

fn init_client_pools(
    config: &GatewayConfig,
    tls_ca_cert: &str,
    client_cert: &mazbri_tls::ManagedCertificate,
    cert_handle: &mazbri_tls::ManagedCertHandle,
    tls_config: &mazbri_tls::TlsConfig,
) -> anyhow::Result<(TarpcClientPool, UpstreamHttp2ClientPool)> {
    let tarpc_pool = TarpcClientPool::new_with_cert_handle(
        tls_ca_cert,
        cert_handle,
        tls_config,
        &config.tarpc,
        config.services.auth.timeout_ms,
    )
    .map_err(|e| anyhow::anyhow!("Failed to create TarpcClientPool: {e}"))?;
    drop(tarpc_pool.spawn_cleanup_task());
    tracing::info!("TarpcClientPool background cleanup task started");
    let upstream_http2_pool =
        UpstreamHttp2ClientPool::new(client_cert, config.tarpc.client_ttl_secs)
            .with_cert_handle(cert_handle.clone())
            .with_tls_config(tls_config.clone())
            .with_channels_per_endpoint(config.tarpc.upstream_h2_channels);
    drop(upstream_http2_pool.spawn_cleanup_task());
    tracing::info!("UpstreamHttp2ClientPool background cleanup task started");
    Ok((tarpc_pool, upstream_http2_pool))
}

async fn init_auth(
    config: &GatewayConfig,
    db: &Arc<PgPool>,
    jwt_secret: String,
    tarpc_pool: TarpcClientPool,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> (AuthState, Arc<AuthService>, TenantStatusAndWhitelistCache) {
    let extra_jwt_keys = crate::crypto::load_platform_hs256_jwt_keys(db)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error, "Failed to load extra platform HS256 JWT keys");
            Vec::new()
        });
    let base_jwt_kid = config.auth.jwt_kid.clone();
    let base_jwt_secret = jwt_secret.clone();
    let jwt_keyring: crate::auth::SharedJwtKeyring = Arc::new(arc_swap::ArcSwap::from_pointee(
        crate::auth::JwtHs256Keyring::new(base_jwt_kid.clone(), base_jwt_secret.clone())
            .with_timed_keys(extra_jwt_keys),
    ));
    {
        let db_reload = Arc::clone(db);
        let keyring_reload = Arc::clone(&jwt_keyring);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate first tick since we just loaded above.
            interval.tick().await;
            loop {
                interval.tick().await;
                match crate::crypto::load_platform_hs256_jwt_keys(&db_reload).await {
                    Ok(keys) => {
                        let updated = crate::auth::JwtHs256Keyring::new(
                            base_jwt_kid.clone(),
                            base_jwt_secret.clone(),
                        )
                        .with_timed_keys(keys);
                        keyring_reload.store(Arc::new(updated));
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "Periodic reload of platform HS256 JWT keys failed; keeping existing keyring"
                        );
                    }
                }
            }
        });
    }
    let tenant_security = TenantStatusAndWhitelistCache::new(Arc::clone(db));
    match tenant_security.warm_all_tenants().await {
        Ok(count) => {
            tracing::info!(
                tenant_count = count,
                "Pre-warmed tenant security & IP whitelist cache"
            );
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Initial tenant security cache warmup failed; spawning background retry warmup"
            );
            crate::warmup::spawn_tenant_security_warmup(tenant_security.clone());
        }
    }
    spawn_periodic_tenant_security_refresh(tenant_security.clone(), shutdown_rx);
    let service = AuthService::new(AuthServiceInit {
        keyring: jwt_keyring.clone(),
        token_expiration_secs: config.auth.token_expiration_secs,
        token_rate_limit_qps: config.auth.token_rate_limit_qps,
        token_rate_limit_burst: config.auth.token_rate_limit_burst,
        tarpc_pool,
        auth_endpoint: config.services.auth.clone(),
        db: Arc::clone(db),
        tenant_security: tenant_security.clone(),
    });
    service.sync_token_rate_limit_from_db().await;
    service.spawn_api_key_cache_watch(
        (**db).clone(),
        config.database.clone(),
        config.config_watch.clone(),
    );
    tracing::info!(
        interval_secs = config.config_watch.interval_secs,
        listen_notify = config.config_watch.listen_notify,
        "API key & IP whitelist config watches started"
    );
    let auth_service = Arc::new(service);
    let auth_state = AuthState::new(jwt_keyring);
    (auth_state, auth_service, tenant_security)
}

fn build_public_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AppState: axum::extract::FromRef<S>,
{
    Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(ready_check))
        .route("/auth/token", post(crate::auth::service::token_handler))
        .route("/openapi.yaml", get(crate::openapi::openapi_yaml))
        .route(
            "/v1/files/{token_with_ext}",
            get(crate::gateway::files_download::download_pdf_handler),
        )
}

fn compression_layer_for(
    config: &GatewayConfig,
    max_connections: usize,
) -> CompressionLayer<And<DefaultPredicate, NotForContentType>> {
    tracing::info!(
        max_connections,
        tcp_nodelay = config.server.tcp_nodelay,
        tcp_keepalive_secs = config.server.tcp_keepalive_secs,
        http1_keep_alive = config.server.http1_keep_alive,
        http1_header_read_timeout_secs = config.server.http1_header_read_timeout_secs,
        compression_enabled = config.server.compression_enabled,
        "Gateway HTTP transport settings"
    );
    let predicate = DefaultPredicate::new().and(NotForContentType::new("application/pdf"));
    if config.server.compression_enabled {
        tracing::info!("Response compression enabled");
        CompressionLayer::new().compress_when(predicate)
    } else {
        tracing::info!("Response compression disabled (proxy disconnect governance)");
        CompressionLayer::new().no_gzip().compress_when(predicate)
    }
}

async fn load_routes_and_warmup(
    db: &PgPool,
    tarpc_pool: &TarpcClientPool,
    upstream_http2_pool: &UpstreamHttp2ClientPool,
    config: &GatewayConfig,
) -> anyhow::Result<crate::route_source::GatewayRouteEngine> {
    let route_engine = crate::route_source::load_route_engine(db).await?;
    if route_engine.is_empty() {
        match crate::route_source::check_tenants_count(db).await {
            Ok(0) => {
                tracing::info!(
                    "Gateway is in bootstrap mode (no tenants configured). Awaiting configuration."
                );
            }
            _ => {
                tracing::warn!(
                    "No active gateway route rules loaded from database; proxy requests will return no-route errors"
                );
            }
        }
    } else {
        tracing::info!(
            route_count = route_engine.route_count(),
            "Loaded gateway route rules from database"
        );
    }
    tracing::info!("Spawning background downstream warmups");
    crate::warmup::spawn_warmups(tarpc_pool, upstream_http2_pool, &config.services);
    Ok(route_engine)
}

fn init_cbpro_client(
    config: &GatewayConfig,
    cert_handle: &mazbri_tls::ManagedCertHandle,
    tls_config: &mazbri_tls::TlsConfig,
) -> Option<CBProClient> {
    let endpoint = config.services.cbpro.as_ref()?;
    CBProClient::new_dynamic(
        endpoint.clone(),
        cert_handle,
        tls_config,
        config.tarpc.client_ttl_secs,
    )
    .inspect_err(|error| {
        tracing::warn!(
            error = %error,
            url = %endpoint.url(),
            "Failed to initialize CBPro client; fallback support disabled"
        );
    })
    .ok()
}

fn init_cbpro_ext_client(
    config: &GatewayConfig,
    cert_handle: &mazbri_tls::ManagedCertHandle,
    tls_config: &mazbri_tls::TlsConfig,
) -> Option<CBProExtClient> {
    let endpoint = config.services.cbpro_ext.as_ref()?;
    CBProExtClient::new_dynamic(
        endpoint.clone(),
        cert_handle,
        tls_config,
        config.tarpc.client_ttl_secs,
    )
    .inspect_err(|error| {
        tracing::warn!(
            error = %error,
            url = %endpoint.url(),
            "Failed to initialize CBPro-Ext client; runtime decision support disabled"
        );
    })
    .ok()
}

fn spawn_ratelimit_health_monitor(
    cache: crate::service_health_cache::ServiceHealthCache,
    tarpc_pool: TarpcClientPool,
    ratelimit_endpoint: crate::config::ServiceEndpoint,
) {
    spawn_supervised("service-health-monitor", async move {
        let mut last_state = ServiceHealthState::Unknown;
        let mut saw_unhealthy = false;
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            let current = cache.get("mazbri-ratelimit").await.state;
            if current == last_state {
                continue;
            }
            match current {
                ServiceHealthState::Unhealthy => {
                    saw_unhealthy = true;
                    tarpc_pool.remove_client(ratelimit_endpoint.url());
                    tracing::info!(
                        service = "mazbri-ratelimit",
                        "Removed cached tarpc client after health became unhealthy"
                    );
                }
                ServiceHealthState::Healthy if saw_unhealthy => {
                    tarpc_pool.remove_client(ratelimit_endpoint.url());
                    saw_unhealthy = false;
                    tracing::info!(
                        service = "mazbri-ratelimit",
                        "Removed cached tarpc client after health recovered"
                    );
                }
                ServiceHealthState::Healthy | ServiceHealthState::Unknown => {}
            }
            last_state = current;
        }
    });
}

const CALLBACK_SECRET_RESOLVE_TIMEOUT: Duration = Duration::from_secs(2);
const CACHE_CONFIG_PERIODIC_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

struct GatewayCallbackSecretResolver {
    crypto_state: crate::crypto::TenantCryptoState,
    main_handle: tokio::runtime::Handle,
    resolve_timeout: Duration,
}

impl GatewayCallbackSecretResolver {
    async fn dispatch_on_handle<F, Fut>(
        main_handle: &tokio::runtime::Handle,
        resolve_timeout: Duration,
        task: F,
    ) -> Result<String, mazbri_callback::SecretResolveError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, mazbri_callback::SecretResolveError>> + Send + 'static,
    {
        let join_handle = main_handle.spawn(async move { task().await });
        match tokio::time::timeout(resolve_timeout, join_handle).await {
            Ok(Ok(res)) => res,
            Ok(Err(join_err)) => Err(mazbri_callback::SecretResolveError::Transient(format!(
                "main runtime secret resolution task aborted: {join_err}"
            ))),
            Err(_) => Err(mazbri_callback::SecretResolveError::Transient(format!(
                "callback secret resolution timed out after {}ms",
                resolve_timeout.as_millis()
            ))),
        }
    }
}

#[async_trait::async_trait]
impl mazbri_callback::CallbackSecretResolver for GatewayCallbackSecretResolver {
    async fn resolve_secret(
        &self,
        subscription_id: uuid::Uuid,
        stored_secret: &str,
    ) -> Result<String, mazbri_callback::SecretResolveError> {
        let crypto_state = self.crypto_state.clone();
        let stored_secret = stored_secret.to_string();
        Self::dispatch_on_handle(
            &self.main_handle,
            self.resolve_timeout,
            move || async move {
                crypto_state
                    .decrypt_callback_secret(subscription_id, &stored_secret)
                    .await
            },
        )
        .await
    }
}

fn callback_db_config(base: &mazbri_core::DatabaseConfig) -> mazbri_core::DatabaseConfig {
    let mut cfg = base.clone();
    cfg.min_connections = 1;
    cfg.max_connections = 4;
    let base_name = cfg
        .application_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| cfg.name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("mazbri-gateway");
    cfg.application_name = Some(format!("{base_name}-callback"));
    cfg
}

fn spawn_isolated_callback_worker_with_pool<F, Fut>(
    cb_cfg: mazbri_callback::CallbackWorkerConfig,
    ssrf_cfg: mazbri_core::net::ssrf::SsrfConfig,
    secret_resolver: Arc<dyn mazbri_callback::CallbackSecretResolver>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    pool_factory: F,
) -> anyhow::Result<CallbackWorkerRuntimeHandle>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<Arc<PgPool>>> + Send + 'static,
{
    let thread_handle = std::thread::Builder::new()
        .name("callback-rt".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("callback-worker")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        "Failed to build isolated Tokio runtime for CallbackWorker"
                    );
                    return;
                }
            };
            rt.block_on(async move {
                let cb_pool = match pool_factory().await {
                    Ok(pool) => pool,
                    Err(error) => {
                        tracing::error!(
                            error = %error,
                            "Failed to initialize dedicated DB pool for isolated CallbackWorker"
                        );
                        return;
                    }
                };
                let ssrf = mazbri_core::net::ssrf::SsrfChecker::from_config(&ssrf_cfg);
                let worker = match CallbackWorker::with_ssrf((*cb_pool).clone(), &cb_cfg, ssrf) {
                    Ok(worker) => worker.with_secret_resolver(secret_resolver),
                    Err(error) => {
                        tracing::error!(
                            error = %error,
                            "Failed to initialize isolated CallbackWorker"
                        );
                        cb_pool.close().await;
                        return;
                    }
                };
                worker.run_until_shutdown(shutdown_rx).await;
                cb_pool.close().await;
                tracing::info!("Isolated CallbackWorker DB pool closed inside callback-rt");
            });
        })
        .map_err(|err| anyhow::anyhow!("Failed to spawn callback-rt thread: {err}"))?;
    Ok(CallbackWorkerRuntimeHandle {
        join_handle: Some(thread_handle),
    })
}

fn spawn_isolated_callback_worker(
    config: &GatewayConfig,
    proxy_state: &ProxyState,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<CallbackWorkerRuntimeHandle> {
    let cb_db_cfg = callback_db_config(&config.database);
    let cb_cfg = config.callback.to_runtime();
    let ssrf_cfg = config.ssrf.clone();
    let resolver: Arc<dyn mazbri_callback::CallbackSecretResolver> =
        Arc::new(GatewayCallbackSecretResolver {
            crypto_state: proxy_state.crypto_state.clone(),
            main_handle: tokio::runtime::Handle::current(),
            resolve_timeout: CALLBACK_SECRET_RESOLVE_TIMEOUT,
        });
    spawn_isolated_callback_worker_with_pool(
        cb_cfg,
        ssrf_cfg,
        resolver,
        shutdown_rx,
        move || async move { mazbri_core::create_pool(&cb_db_cfg, None).await },
    )
}

fn spawn_background_workers(
    config: &GatewayConfig,
    db: &PgPool,
    route_engine: &Arc<arc_swap::ArcSwap<crate::route_source::GatewayRouteEngine>>,
    admin_state: Option<&Arc<AdminState>>,
    proxy_state: &ProxyState,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<CallbackWorkerRuntimeHandle> {
    if let Some(client) = proxy_state.cbpro_client.clone() {
        crate::warmup::spawn_cbpro_warmup(client);
    }
    let callback_worker = spawn_isolated_callback_worker(config, proxy_state, shutdown_rx.clone())?;
    spawn_periodic_product_detail_refresh(
        proxy_state.product_service.clone(),
        config.product_cache.cache_ttl_secs,
        shutdown_rx.clone(),
    );
    if config.cache_database.is_some() {
        spawn_periodic_cache_config_refresh(
            proxy_state.product_service.clone(),
            shutdown_rx.clone(),
        );
    }
    spawn_periodic_callback_subscription_refresh(db.clone(), shutdown_rx.clone());
    tracing::info!(
        worker_count = config.callback.worker_count,
        batch_size = config.callback.batch_size,
        max_concurrent = config.callback.max_concurrent_deliveries,
        "Isolated CallbackWorker runtime started (callback-rt, 2 worker threads)"
    );
    let bypass_warmup_notify = config.services.bypass.as_ref().and_then(|bypass| {
        crate::warmup::spawn_bypass_channel_warmup(
            proxy_state.upstream_http2_pool.clone(),
            route_engine.clone(),
            format!("https://{}", bypass.url()),
            config.bypass_warmup.clone(),
            shutdown_rx,
        )
    });
    let route_reload_status = crate::route_reload::RouteReloadStatus::new(&config.route_reload);
    crate::route_reload::spawn_route_hot_reload(
        db.clone(),
        config.database.clone(),
        route_engine.clone(),
        config.route_reload.clone(),
        route_reload_status.clone(),
        bypass_warmup_notify,
    );
    if let Some(admin) = admin_state {
        admin.set_routes_status_provider({
            let status = route_reload_status;
            move || {
                serde_json::to_value(status.snapshot())
                    .unwrap_or_else(|_| serde_json::json!({ "error": "serialize_failed" }))
            }
        });
    }
    tracing::info!(
        interval_secs = config.route_reload.interval_secs,
        listen_notify = config.route_reload.listen_notify,
        "Route hot-reload background task started"
    );
    spawn_config_watches(config, db, proxy_state);
    Ok(callback_worker)
}

fn spawn_config_watches(config: &GatewayConfig, db: &PgPool, proxy_state: &ProxyState) {
    let product_service_for_watch = proxy_state.product_service.clone();
    let circuit_breakers_for_watch = proxy_state.circuit_breakers.clone();
    let product_watch_state = Arc::new(std::sync::Mutex::new(ProductWatchState::default()));
    mazbri_core::config_watch::spawn_config_watch_fallible(
        db.clone(),
        config.database.clone(),
        config.config_watch.clone(),
        mazbri_core::config_watch::PRODUCT_DETAIL_VERSION_KEY,
        "gateway-product-detail",
        move |version| {
            let product_service = product_service_for_watch.clone();
            let circuit_breakers = circuit_breakers_for_watch.clone();
            let watch_state = Arc::clone(&product_watch_state);
            async move {
                handle_product_detail_version_change(
                    version,
                    &watch_state,
                    || circuit_breakers.invalidate_all(),
                    || product_service.clear_cache(),
                    async { product_service.warm_tenant_product_detail_cache().await },
                )
                .await
            }
        },
    );
    let product_service_for_cache_l1 = proxy_state.product_service.clone();
    mazbri_core::config_watch::spawn_config_watch_fallible(
        db.clone(),
        config.database.clone(),
        config.config_watch.clone(),
        mazbri_core::config_watch::CACHE_L1_VERSION_KEY,
        "gateway-cache-l1",
        move |version| {
            let product_service = product_service_for_cache_l1.clone();
            async move {
                match product_service.refresh_cache_config_snapshot().await {
                    Ok(count) => {
                        tracing::info!(
                            version,
                            active_tenants = count,
                            "Refreshed cache_configs active snapshot after config watch update"
                        );
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            version,
                            error = %error,
                            "cache_configs active snapshot refresh after config watch failed; scheduling backoff retry"
                        );
                        false
                    }
                }
            }
        },
    );
    let db_for_callback_watch = db.clone();
    mazbri_core::config_watch::spawn_config_watch_fallible(
        db.clone(),
        config.database.clone(),
        config.config_watch.clone(),
        mazbri_core::config_watch::CALLBACK_SUBSCRIPTION_VERSION_KEY,
        "gateway-callback-subscription",
        move |version| {
            let db = db_for_callback_watch.clone();
            async move {
                match crate::gateway::post_response::refresh_callback_subscription_snapshot(&db)
                    .await
                {
                    Ok(count) => {
                        tracing::info!(
                            version,
                            active_subscriptions = count,
                            "Refreshed callback_subscriptions active snapshot after config watch update"
                        );
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            version,
                            error = %error,
                            "callback_subscriptions active snapshot refresh after config watch failed; scheduling backoff retry"
                        );
                        false
                    }
                }
            }
        },
    );
    tracing::info!(
        interval_secs = config.config_watch.interval_secs,
        listen_notify = config.config_watch.listen_notify,
        "Product detail, cache L1, and callback subscription config watches started"
    );
}

fn periodic_product_refresh_interval(cache_ttl_secs: u64) -> Option<Duration> {
    if cache_ttl_secs == 0 {
        return None;
    }
    Some(Duration::from_secs((cache_ttl_secs / 2).clamp(1, 180)))
}

fn spawn_periodic_product_detail_refresh(
    product_service: Arc<ProductService>,
    cache_ttl_secs: u64,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let Some(refresh_interval) = periodic_product_refresh_interval(cache_ttl_secs) else {
        return;
    };
    spawn_supervised("product-detail-periodic-refresh", async move {
        let mut interval = tokio::time::interval(refresh_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate first tick because startup already warmed the cache.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match product_service.warm_tenant_product_detail_cache().await {
                        Ok(count) => {
                            tracing::debug!(
                                entry_count = count,
                                "Periodic product detail cache refresh succeeded"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "Periodic product detail cache refresh failed; retaining existing entries"
                            );
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    tracing::info!(
        interval_secs = refresh_interval.as_secs(),
        "Periodic product detail cache refresh task started"
    );
}

fn spawn_periodic_cache_config_refresh(
    product_service: Arc<ProductService>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    spawn_supervised("cache-config-periodic-refresh", async move {
        let mut interval = tokio::time::interval(CACHE_CONFIG_PERIODIC_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate first tick because startup already triggered the initial snapshot load.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match product_service.refresh_cache_config_snapshot().await {
                        Ok(count) => {
                            tracing::debug!(
                                active_tenants = count,
                                "Periodic cache_configs active snapshot refresh succeeded"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "Periodic cache_configs active snapshot refresh failed; retaining previous snapshot"
                            );
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    tracing::info!(
        interval_secs = CACHE_CONFIG_PERIODIC_REFRESH_INTERVAL.as_secs(),
        "Periodic cache_configs active snapshot refresh task started"
    );
}

const CALLBACK_SUBSCRIPTION_PERIODIC_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

async fn warmup_callback_subscription_snapshot(
    db: &PgPool,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
    let db_owned = db.clone();
    tokio::spawn(async move {
        let mut backoff_secs = 1_u64;
        loop {
            match crate::gateway::post_response::refresh_callback_subscription_snapshot(&db_owned)
                .await
            {
                Ok(count) => {
                    tracing::info!(
                        active_subscriptions = count,
                        "Initial callback_subscriptions active snapshot loaded"
                    );
                    let _ = ready_tx.send(true);
                    break;
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        retry_in_secs = backoff_secs,
                        "Initial callback_subscriptions active snapshot load failed; retrying with backoff"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                    backoff_secs = (backoff_secs.saturating_mul(2)).min(30);
                }
            }
        }
    });
    if tokio::time::timeout(
        Duration::from_millis(800),
        ready_rx.wait_for(|ready| *ready),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            "Initial callback_subscriptions active snapshot warmup exceeded 800ms budget; continuing startup while background load completes"
        );
    }
}

fn spawn_periodic_callback_subscription_refresh(
    db: PgPool,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    spawn_supervised("callback-subscription-periodic-refresh", async move {
        let mut interval = tokio::time::interval(CALLBACK_SUBSCRIPTION_PERIODIC_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate first tick because startup already triggered the initial snapshot load.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match crate::gateway::post_response::refresh_callback_subscription_snapshot(&db).await {
                        Ok(count) => {
                            tracing::debug!(
                                active_subscriptions = count,
                                "Periodic callback_subscriptions active snapshot refresh succeeded"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "Periodic callback_subscriptions active snapshot refresh failed; retaining previous snapshot"
                            );
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    tracing::info!(
        interval_secs = CALLBACK_SUBSCRIPTION_PERIODIC_REFRESH_INTERVAL.as_secs(),
        "Periodic callback_subscriptions active snapshot refresh task started"
    );
}

fn spawn_periodic_tenant_security_refresh(
    tenant_security: TenantStatusAndWhitelistCache,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    const REFRESH_INTERVAL: Duration = Duration::from_secs(150);
    spawn_supervised("tenant-security-periodic-refresh", async move {
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate first tick because startup already warmed the cache.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match tenant_security.warm_all_tenants().await {
                        Ok(count) => {
                            tracing::debug!(
                                tenant_count = count,
                                "Periodic tenant security & IP whitelist cache refresh succeeded"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "Periodic tenant security cache refresh failed; retaining existing entries"
                            );
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    tracing::info!(
        interval_secs = REFRESH_INTERVAL.as_secs(),
        "Periodic tenant security & IP whitelist cache refresh task started"
    );
}

fn build_balance_cache(
    config: &GatewayConfig,
    redis: &mazbri_core::redis::RedisClient,
    billing_state: Option<&BillingMiddlewareState>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Option<SharedBalancePrecheckCache> {
    if config.billing.enabled
        && config.billing.balance_check.enabled
        && config.billing.balance_check.cache.enabled
    {
        let cfg = &config.billing.balance_check.cache;
        let cache_cfg = BalanceCacheConfig {
            enabled: true,
            l1_ttl: Duration::from_millis(cfg.l1_ttl_ms.max(1)),
            l2_ttl_secs: cfg.l2_ttl_secs.max(1),
            high_balance_threshold: rust_decimal::Decimal::from(cfg.high_balance_threshold_yuan),
            high_balance_l1_ttl: Duration::from_secs(cfg.high_balance_l1_ttl_secs.max(1)),
            high_balance_l2_ttl_secs: cfg.high_balance_l2_ttl_secs.max(1),
            l1_max_capacity: 50_000,
        };
        tracing::info!(
            l1_ttl_ms = mazbri_core::num::millis_u64(cache_cfg.l1_ttl),
            l2_ttl_secs = cache_cfg.l2_ttl_secs,
            high_balance_threshold_yuan = cfg.high_balance_threshold_yuan,
            high_balance_l1_ttl_secs = cfg.high_balance_l1_ttl_secs,
            high_balance_l2_ttl_secs = cfg.high_balance_l2_ttl_secs,
            warmup_limit = cfg.warmup_limit,
            idle_refresh_interval_secs = cfg.idle_refresh_interval_secs,
            "Balance precheck cache enabled (tiered L1 memory + async L2 Redis)"
        );
        let mut cache = BalancePrecheckCache::new(redis.clone(), &cache_cfg);
        if let Some(billing) = billing_state {
            let billing_service = Arc::clone(&billing.billing_service);
            cache = cache.with_l3_fetcher(move |tenant_id| {
                let billing_service = Arc::clone(&billing_service);
                async move {
                    billing_service
                        .get_balance(tenant_id)
                        .await
                        .map(|b| b.available)
                        .map_err(|e| e.to_string())
                }
            });
        }
        let shared_cache = Arc::new(cache);
        if cfg.warmup_limit > 0
            && let Some(billing) = billing_state
        {
            spawn_balance_cache_startup_warmup(
                Arc::clone(&shared_cache),
                Arc::clone(&billing.billing_service),
                cfg.warmup_limit,
            );
            if cfg.idle_refresh_interval_secs > 0 {
                spawn_balance_cache_idle_refresh(
                    Arc::clone(&shared_cache),
                    Arc::clone(&billing.billing_service),
                    cache_cfg.high_balance_threshold,
                    cfg.warmup_limit,
                    cfg.idle_refresh_interval_secs,
                    shutdown_rx,
                );
            }
        }
        Some(shared_cache)
    } else {
        tracing::info!("Balance precheck cache disabled");
        None
    }
}

fn spawn_balance_cache_startup_warmup(
    warmup_cache: SharedBalancePrecheckCache,
    warmup_billing: Arc<BillingService>,
    warmup_limit: usize,
) {
    tokio::spawn(async move {
        use rand::RngExt;
        let jitter_ms = rand::rng().random_range(0_u64..=500);
        if jitter_ms > 0 {
            tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
        }
        match tokio::time::timeout(
            Duration::from_secs(5),
            warmup_billing.list_active_balances(warmup_limit),
        )
        .await
        {
            Ok(Ok(rows)) => {
                let fetched = rows.len();
                let installed = warmup_cache.put_warm_balances(rows);
                tracing::info!(
                    fetched,
                    installed,
                    warmup_limit,
                    jitter_ms,
                    "Balance precheck cache startup warmup completed"
                );
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    error = %error,
                    warmup_limit,
                    "Balance precheck cache startup warmup query failed; continuing fail-open"
                );
            }
            Err(_) => {
                tracing::warn!(
                    warmup_limit,
                    "Balance precheck cache startup warmup timed out after 5s; continuing fail-open"
                );
            }
        }
    });
}

fn record_idle_refresh_metric(result: &'static str, count: usize) {
    if count > 0 {
        crate::gateway::metrics::BALANCE_IDLE_REFRESH_TOTAL
            .with_label_values(&[result])
            .inc_by(f64::from(u32::try_from(count).unwrap_or(u32::MAX)));
    }
}

fn spawn_balance_cache_idle_refresh(
    cache: SharedBalancePrecheckCache,
    billing_service: Arc<BillingService>,
    high_balance_threshold: rust_decimal::Decimal,
    warmup_limit: usize,
    interval_secs: u64,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    spawn_supervised("balance-cache-idle-refresh", async move {
        use rand::RngExt;
        loop {
            let jitter_secs = rand::rng().random_range(0_u64..=15);
            let sleep_dur = Duration::from_secs(interval_secs.saturating_add(jitter_secs));
            tokio::select! {
                () = tokio::time::sleep(sleep_dur) => {}
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
            let fence = cache.snapshot_idle_refresh_fence();
            match tokio::time::timeout(
                Duration::from_secs(5),
                billing_service.list_high_balances(high_balance_threshold, warmup_limit),
            )
            .await
            {
                Ok(Ok(rows)) => {
                    let fetched = rows.len();
                    let stats = cache.refresh_idle_balances(fence, rows).await;
                    record_idle_refresh_metric("filled_from_l2", stats.filled_from_l2);
                    record_idle_refresh_metric("installed_from_l3", stats.installed_from_l3);
                    record_idle_refresh_metric(
                        "skipped_hot_or_pending",
                        stats.skipped_hot_or_pending,
                    );
                    record_idle_refresh_metric("skipped_fenced", stats.skipped_fenced);
                    record_idle_refresh_metric("skipped_low_tier", stats.skipped_low_tier);
                    tracing::debug!(
                        fetched,
                        filled_from_l2 = stats.filled_from_l2,
                        installed_from_l3 = stats.installed_from_l3,
                        skipped_hot_or_pending = stats.skipped_hot_or_pending,
                        skipped_fenced = stats.skipped_fenced,
                        skipped_low_tier = stats.skipped_low_tier,
                        "Balance cache idle keepalive round completed"
                    );
                }
                Ok(Err(error)) => {
                    record_idle_refresh_metric("error", 1);
                    tracing::warn!(
                        error = %error,
                        warmup_limit,
                        "Balance cache idle keepalive query failed; skipping round"
                    );
                }
                Err(_) => {
                    record_idle_refresh_metric("timeout", 1);
                    tracing::warn!(
                        warmup_limit,
                        "Balance cache idle keepalive query timed out after 5s; skipping round"
                    );
                }
            }
        }
    });
    tracing::info!(
        interval_secs,
        warmup_limit,
        %high_balance_threshold,
        "Balance precheck cache background idle keepalive task started"
    );
}

fn build_protected_routes(app_state: &AppState, _config: &GatewayConfig) -> Router<AppState> {
    if app_state.billing_state.is_some() {
        let balance_check_middleware = if app_state.balance_check_enabled {
            Some(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::gateway::balance_check_middleware,
            ))
        } else {
            None
        };
        let ratelimit_middleware = axum::middleware::from_fn_with_state(
            app_state.clone(),
            crate::auth::ratelimit_middleware,
        );
        let auth_middleware = axum::middleware::from_fn_with_state(
            app_state.clone(),
            crate::auth::jwt_auth_middleware,
        );
        let mut proxy_route = post(unified_gateway_handler);
        if let Some(middleware) = balance_check_middleware {
            proxy_route = proxy_route.route_layer(middleware);
        }
        proxy_route = proxy_route.route_layer(ratelimit_middleware);
        proxy_route = proxy_route.route_layer(auth_middleware);
        proxy_route = proxy_route.route_layer(axum::middleware::from_fn_with_state(
            app_state.clone(),
            crate::gateway::rejection_log::rejection_access_log_middleware,
        ));
        let router = Router::new().route("/api/v1/gateway", proxy_route);
        tracing::info!(
            "Billing hooks enabled: balance_check={}, proxy_usage_record={}",
            app_state.balance_check_enabled,
            app_state.usage_record_enabled
        );
        router
    } else {
        Router::new()
            .route("/api/v1/gateway", post(unified_gateway_handler))
            .route_layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::auth::ratelimit_middleware,
            ))
            .route_layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::auth::jwt_auth_middleware,
            ))
            .route_layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::gateway::rejection_log::rejection_access_log_middleware,
            ))
    }
}

async fn create_billing_state(
    config: &GatewayConfig,
    db: &Arc<PgPool>,
) -> anyhow::Result<(Option<BillingMiddlewareState>, bool)> {
    if !config.billing.enabled {
        tracing::info!("Billing middleware disabled by configuration");
        return Ok((None, false));
    }
    let (billing_db, billing_db_independent): (Arc<PgPool>, bool) =
        if let Some(ref billing_config) = config.billing_database {
            let pool = mazbri_core::create_pool(billing_config, None)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to connect to billing database: {e}"))?;
            tracing::info!("Connected to billing database");
            (pool, true)
        } else {
            tracing::info!("Using main database for billing");
            (Arc::clone(db), false)
        };
    let billing_service = Arc::new(BillingService::with_pgpool(
        Arc::clone(&billing_db),
        BillingServiceConfig::default(),
    ));
    Ok((
        Some(BillingMiddlewareState::new(billing_service)),
        billing_db_independent,
    ))
}
fn build_cors_layer(config: &crate::config::CorsConfig) -> CorsLayer {
    let methods = [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
        Method::OPTIONS,
    ];
    let headers = [
        header::AUTHORIZATION,
        header::CONTENT_TYPE,
        header::ACCEPT,
        header::HeaderName::from_static("x-request-id"),
        header::HeaderName::from_static("x-trace-id"),
        header::HeaderName::from_static("x-span-id"),
        header::HeaderName::from_static("x-parent-span-id"),
        header::HeaderName::from_static("traceparent"),
    ];
    let exposed = [
        header::HeaderName::from_static("x-request-id"),
        header::HeaderName::from_static("traceparent"),
        header::RETRY_AFTER,
        header::HeaderName::from_static("ratelimit-policy"),
        header::HeaderName::from_static("ratelimit"),
    ];

    if config.has_wildcard() {
        tracing::info!("CORS wildcard origin enabled; credentials disabled.");
        return CorsLayer::new()
            .allow_origin(AllowOrigin::any())
            .allow_methods(methods)
            .allow_headers(headers)
            .expose_headers(exposed);
    }

    let mut origins = Vec::new();
    let mut invalid_origins = Vec::new();
    for origin in &config.allowed_origins {
        match origin.parse() {
            Ok(parsed) => origins.push(parsed),
            Err(e) => {
                invalid_origins.push(format!("'{origin}': {e}"));
            }
        }
    }
    if !invalid_origins.is_empty() {
        tracing::error!(
            invalid_origins = %invalid_origins.join(", "),
            "Invalid CORS origins detected; this indicates a configuration validation bug"
        );
    }
    if origins.is_empty() {
        tracing::info!("CORS: no allowed_origins configured; cross-origin browser access denied");
        return CorsLayer::new();
    }
    tracing::info!(
        origin_count = origins.len(),
        origins = %config.allowed_origins.join(", "),
        allow_credentials = config.allow_credentials,
        "CORS configured with allowed origins"
    );
    let mut cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(methods)
        .allow_headers(headers)
        .expose_headers(exposed);
    if config.allow_credentials {
        cors = cors.allow_credentials(true);
    }
    cors
}
fn spawn_supervised<F>(name: &'static str, fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        fut.await;
        tracing::warn!(
            task = name,
            "Background task exited unexpectedly (non-panic)."
        );
    });
}

async fn concurrency_limit_middleware(
    axum::extract::State(limit): axum::extract::State<Arc<Semaphore>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let permit: OwnedSemaphorePermit = if let Ok(permit) = limit.clone().try_acquire_owned() {
        permit
    } else {
        GATEWAY_OVERLOAD_REJECT_TOTAL.inc();
        return ProxyError::ServiceUnavailable(
            "Service temporarily overloaded; retry later".to_string(),
        )
        .into_response();
    };
    let response = next.run(req).await;
    drop(permit);
    response
}

async fn normalize_limit_errors_middleware(req: Request<Body>, next: Next) -> Response {
    let response = next.run(req).await;
    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let status = response.status();
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        let mut replaced = crate::gateway::response::gateway_error_response(
            status,
            ProxyError::PayloadTooLarge(String::new()).error_code(),
            "Payload Too Large: Request body exceeds size limit",
            request_id,
        );
        carry_trace_headers(response.headers(), replaced.headers_mut());
        return replaced;
    }
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_length = response
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if content_type.contains("application/json") && content_length.is_some_and(|n| n > 0) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(_) => axum::body::Bytes::new(),
    };
    if !bytes.is_empty() {
        let looks_json = bytes.first() == Some(&b'{') || bytes.first() == Some(&b'[');
        if looks_json || content_type.contains("application/json") {
            return Response::from_parts(parts, Body::from(bytes));
        }
    }
    let (code, message) = crate::gateway::response::status_error_code(status);
    let mut replaced =
        crate::gateway::response::gateway_error_response(status, code, message, request_id);
    carry_trace_headers(&parts.headers, replaced.headers_mut());
    replaced
}

fn carry_trace_headers(from: &axum::http::HeaderMap, to: &mut axum::http::HeaderMap) {
    for name in ["x-request-id", "traceparent"] {
        if let Some(value) = from.get(name) {
            to.insert(name, value.clone());
        }
    }
}

fn handle_panic(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    GATEWAY_PANIC_TOTAL.inc();
    let detail = match err.downcast::<String>() {
        Ok(s) => *s,
        Err(other) => other
            .downcast_ref::<&str>()
            .map_or_else(|| "unknown panic".to_string(), |s| (*s).to_string()),
    };
    tracing::error!(
        event = "panic",
        panic = %detail,
        message = "Request handler panicked; returning 500 JSON"
    );
    ProxyError::InternalError("Internal Server Error".to_string()).into_response()
}

async fn build_usage_event_producer(
    config: &GatewayConfig,
    billing_state: Option<&BillingMiddlewareState>,
) -> Option<Arc<mazbri_billing::UsageEventProducer>> {
    let cfg = &config.billing.usage_events;
    if !config.billing.enabled || !cfg.redpanda_enabled() {
        tracing::info!("Usage event sink: outbox (redpanda disabled)");
        return None;
    }
    match mazbri_billing::UsageEventProducer::connect(cfg).await {
        Ok(handles) => {
            tracing::info!(
                topic = %cfg.topic,
                brokers = ?cfg.brokers,
                "Usage event sink: redpanda (async batch enqueue)"
            );
            if let Some(billing) = billing_state {
                let service = billing.billing_service.clone();
                tokio::spawn(async move {
                    drain_failed_usage_events(handles.failed_rx, service).await;
                });
            } else {
                tokio::spawn(async move {
                    let mut rx = handles.failed_rx;
                    while let Some(event) = rx.recv().await {
                        tracing::error!(
                            event_id = %event.event_id,
                            tenant_id = %event.tenant_id,
                            "Usage event produce failed but billing is disabled; event dropped (reconcile needed)"
                        );
                    }
                });
            }
            Some(Arc::new(handles.producer))
        }
        Err(error) => {
            tracing::error!(error = %error, "Usage event producer connect failed; falling back to outbox path");
            None
        }
    }
}

async fn drain_failed_usage_events(
    mut failed_rx: tokio::sync::mpsc::Receiver<mazbri_billing::UsageOutboxEvent>,
    service: Arc<mazbri_billing::BillingService>,
) {
    while let Some(event) = failed_rx.recv().await {
        match crate::gateway::post_response::deliver_usage_event(&service, event, 4).await {
            crate::gateway::post_response::Delivery::Done => {}
            crate::gateway::post_response::Delivery::Transient(event, error) => {
                tracing::warn!(
                    event_id = %event.event_id,
                    error = %error,
                    "background usage event outbox failed; deferring"
                );
                crate::gateway::post_response::defer_usage_event(&service, *event);
            }
        }
    }
}
#[derive(Debug, Default)]
struct ProductWatchState {
    last_breaker_reset_version: Option<i64>,
    last_cleared_version: Option<i64>,
}

async fn handle_product_detail_version_change<B, C, W>(
    version: i64,
    watch_state: &std::sync::Mutex<ProductWatchState>,
    reset_breakers: B,
    clear_products: C,
    warm_fut: W,
) -> bool
where
    B: FnOnce(),
    C: FnOnce(),
    W: Future<Output = anyhow::Result<usize>>,
{
    let should_reset_breakers = {
        let mut guard = watch_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.last_breaker_reset_version == Some(version) {
            false
        } else {
            guard.last_breaker_reset_version = Some(version);
            true
        }
    };
    if should_reset_breakers {
        reset_breakers();
    }

    match warm_fut.await {
        Ok(_) => true,
        Err(error) => {
            let should_clear = {
                let mut guard = watch_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.last_cleared_version == Some(version) {
                    false
                } else {
                    guard.last_cleared_version = Some(version);
                    true
                }
            };
            if should_clear {
                clear_products();
            }
            tracing::warn!(
                version,
                cleared = should_clear,
                error = %error,
                "Product detail cache warm after config watch failed; scheduling backoff retry"
            );
            false
        }
    }
}

#[cfg(test)]
#[path = "router_panic_tests.rs"]
mod panic_isolation_tests;

#[cfg(test)]
mod watch_dedup_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn product_detail_watch_deduplicates_breaker_reset_and_clear_per_version() {
        let state = std::sync::Mutex::new(ProductWatchState::default());
        let breaker_resets = AtomicUsize::new(0);
        let cache_clears = AtomicUsize::new(0);

        // Version 10 fails twice -> breaker reset & clear happen only once.
        let ok1 = handle_product_detail_version_change(
            10,
            &state,
            || {
                breaker_resets.fetch_add(1, Ordering::SeqCst);
            },
            || {
                cache_clears.fetch_add(1, Ordering::SeqCst);
            },
            async { Err(anyhow::anyhow!("db transient")) },
        )
        .await;
        assert!(!ok1);
        assert_eq!(breaker_resets.load(Ordering::SeqCst), 1);
        assert_eq!(cache_clears.load(Ordering::SeqCst), 1);

        let ok2 = handle_product_detail_version_change(
            10,
            &state,
            || {
                breaker_resets.fetch_add(1, Ordering::SeqCst);
            },
            || {
                cache_clears.fetch_add(1, Ordering::SeqCst);
            },
            async { Err(anyhow::anyhow!("db transient retry")) },
        )
        .await;
        assert!(!ok2);
        assert_eq!(breaker_resets.load(Ordering::SeqCst), 1);
        assert_eq!(cache_clears.load(Ordering::SeqCst), 1);

        // Version advances to 11 and fails -> reset & clear run once more for v11.
        let ok3 = handle_product_detail_version_change(
            11,
            &state,
            || {
                breaker_resets.fetch_add(1, Ordering::SeqCst);
            },
            || {
                cache_clears.fetch_add(1, Ordering::SeqCst);
            },
            async { Err(anyhow::anyhow!("db transient v11")) },
        )
        .await;
        assert!(!ok3);
        assert_eq!(breaker_resets.load(Ordering::SeqCst), 2);
        assert_eq!(cache_clears.load(Ordering::SeqCst), 2);

        // Version 11 succeeds on retry -> no extra reset or clear.
        let ok4 = handle_product_detail_version_change(
            11,
            &state,
            || {
                breaker_resets.fetch_add(1, Ordering::SeqCst);
            },
            || {
                cache_clears.fetch_add(1, Ordering::SeqCst);
            },
            async { Ok(42) },
        )
        .await;
        assert!(ok4);
        assert_eq!(breaker_resets.load(Ordering::SeqCst), 2);
        assert_eq!(cache_clears.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn t2_3_cache_database_guardrails_and_lazy_pool() {
        let default_cfg: mazbri_core::DatabaseConfig = toml::from_str(
            r#"
            host = "127.0.0.1"
            port = 1
            name = "mazbri_cache"
            username = "u"
            password = "p"
            "#,
        )
        .expect("parse");
        let effective = resolve_effective_cache_db_config(&default_cfg);
        assert_eq!(effective.acquire_timeout(), Duration::from_millis(500));

        let explicit_cfg: mazbri_core::DatabaseConfig = toml::from_str(
            r#"
            host = "127.0.0.1"
            port = 1
            name = "mazbri_cache"
            username = "u"
            password = "p"
            acquire_timeout_secs = 30
            "#,
        )
        .expect("parse");
        let effective_explicit = resolve_effective_cache_db_config(&explicit_cfg);
        assert_eq!(
            effective_explicit.acquire_timeout(),
            Duration::from_secs(30)
        );

        // Unreachable port succeeds lazily (returns Ok(Some(pool)), never degrades to None).
        let lazy = build_cache_db_lazy_pool(Some(&default_cfg)).expect("lazy pool");
        assert!(lazy.is_some());

        // Missing credentials_file fails fast at startup.
        let bad_creds: mazbri_core::DatabaseConfig = toml::from_str(
            r#"
            host = "127.0.0.1"
            port = 5432
            name = "mazbri_cache"
            credentials_file = "/nonexistent/path/to/missing.creds"
            "#,
        )
        .expect("parse");
        assert!(build_cache_db_lazy_pool(Some(&bad_creds)).is_err());
    }

    #[test]
    fn t3_5_gateway_product_cache_defaults_fill_30s_and_400ms() {
        let effective = apply_gateway_product_cache_defaults(ProductConfig::default());
        assert_eq!(effective.stale_grace_secs, Some(30));
        assert_eq!(effective.lookup_wait_budget_ms, Some(400));
    }

    #[test]
    fn periodic_product_refresh_interval_bounds() {
        assert_eq!(periodic_product_refresh_interval(0), None);
        assert_eq!(
            periodic_product_refresh_interval(1),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            periodic_product_refresh_interval(60),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            periodic_product_refresh_interval(300),
            Some(Duration::from_secs(150))
        );
        assert_eq!(
            periodic_product_refresh_interval(600),
            Some(Duration::from_secs(180))
        );
    }

    #[tokio::test]
    async fn isolated_callback_worker_closes_pool_in_thread_and_exits_within_3s() {
        struct NoopResolver;
        #[async_trait::async_trait]
        impl mazbri_callback::CallbackSecretResolver for NoopResolver {
            async fn resolve_secret(
                &self,
                _subscription_id: uuid::Uuid,
                stored_secret: &str,
            ) -> Result<String, mazbri_callback::SecretResolveError> {
                Ok(stored_secret.to_string())
            }
        }

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let pool_holder: Arc<std::sync::Mutex<Option<Arc<PgPool>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let pool_holder_clone = Arc::clone(&pool_holder);
        let pool_ready = Arc::new(tokio::sync::Notify::new());
        let pool_ready_clone = Arc::clone(&pool_ready);

        let cb_cfg = mazbri_callback::CallbackWorkerConfig {
            batch_size: 10,
            poll_interval: Duration::from_secs(60),
            worker_count: 1,
            max_concurrent_deliveries: 2,
        };
        let handle = spawn_isolated_callback_worker_with_pool(
            cb_cfg,
            mazbri_core::net::ssrf::SsrfConfig::default(),
            Arc::new(NoopResolver),
            shutdown_rx,
            move || async move {
                let pool = Arc::new(
                    sqlx::postgres::PgPoolOptions::new()
                        .connect_lazy("postgres://u:p@127.0.0.1:1/mazbri_platform")?,
                );
                *pool_holder_clone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&pool));
                pool_ready_clone.notify_one();
                Ok(pool)
            },
        )
        .expect("spawn isolated callback worker");

        tokio::time::timeout(Duration::from_secs(2), pool_ready.notified())
            .await
            .expect("callback runtime created pool");

        let started = std::time::Instant::now();
        shutdown_tx.send(true).expect("send shutdown");
        handle.join_with_timeout(Duration::from_secs(3)).await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "isolated callback worker must exit within 3s"
        );
        let pool = pool_holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("pool recorded");
        assert!(
            pool.is_closed(),
            "dedicated callback pool must be closed inside callback-rt before thread exit"
        );
    }

    #[tokio::test]
    async fn gateway_callback_secret_resolver_maps_shutdown_and_timeout_to_transient() {
        // 1. Timeout maps to SecretResolveError::Transient.
        let current_handle = tokio::runtime::Handle::current();
        let timeout_err = GatewayCallbackSecretResolver::dispatch_on_handle(
            &current_handle,
            Duration::from_millis(30),
            || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok("secret".to_string())
            },
        )
        .await
        .expect_err("must time out");
        assert!(
            matches!(
                timeout_err,
                mazbri_callback::SecretResolveError::Transient(_)
            ),
            "timeout must be Transient, got {timeout_err:?}"
        );

        // 2. Closed main runtime handle maps JoinError to SecretResolveError::Transient.
        let closed_handle = std::thread::spawn(|| {
            let temp_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build temp runtime");
            let handle = temp_rt.handle().clone();
            drop(temp_rt);
            handle
        })
        .join()
        .expect("join temp runtime thread");
        let shutdown_err = GatewayCallbackSecretResolver::dispatch_on_handle(
            &closed_handle,
            Duration::from_secs(1),
            || async { Ok("secret".to_string()) },
        )
        .await
        .expect_err("closed runtime must fail");
        assert!(
            matches!(
                shutdown_err,
                mazbri_callback::SecretResolveError::Transient(_)
            ),
            "closed runtime JoinError must be Transient, got {shutdown_err:?}"
        );
    }

    #[test]
    fn callback_db_config_sets_small_pool_and_suffixes_application_name() {
        let base: mazbri_core::DatabaseConfig = toml::from_str(
            r#"
            host = "127.0.0.1"
            port = 5432
            name = "mazbri_platform"
            application_name = "mazbri-gateway"
            min_connections = 8
            max_connections = 32
            username = "u"
            password = "p"
            "#,
        )
        .expect("parse");
        let cb = callback_db_config(&base);
        assert_eq!(cb.min_connections, 1);
        assert_eq!(cb.max_connections, 4);
        assert_eq!(
            cb.application_name.as_deref(),
            Some("mazbri-gateway-callback")
        );
    }
}
