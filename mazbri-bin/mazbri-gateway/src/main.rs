mod auth;
mod balance_cache;
mod cbpro_client;
mod cbpro_ext_client;
mod config;
mod crypto;
mod gateway;
mod health;
mod http2_upstream_client;
mod openapi;
mod ratelimit;
mod registry_handler;
mod route_reload;
mod route_source;
mod router;
mod service_health_cache;
mod tarpc_client;
mod upstream_contract;
mod warmup;
use crate::auth::JwtKeyManager;
use crate::config::GatewayConfig;
use crate::crypto::register_crypto_metrics;
use crate::gateway::register_proxy_metrics;
use crate::ratelimit::register_local_ratelimit_metrics;
use anyhow::Result;
use mazbri_core::metrics::set_rpc_ready;
use mazbri_core::{
    config::{
        PureBootstrap, ServiceConfig, ValidateConfig, build_log_routes, get_cert_service_token,
        load_toml,
    },
    create_pool, init_tracing_with_routes, register_log_writer_metrics, register_metrics,
};
use mazbri_registry::{
    ConfigCenterRegistry, ConfigHandler, HttpConfigClientBuilder, ServiceRegistry,
};
use mazbri_service::start_simple_admin_server;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;
#[tokio::main]
async fn main() -> Result<()> {
    let bootstrap_path = mazbri_core::config::resolve_bootstrap_path_mandatory()?;
    let bootstrap: PureBootstrap = load_toml(&bootstrap_path)?;
    let service = bootstrap.service_name.name();
    let service_name = service.as_str().to_owned();
    let log_routes = build_log_routes(&bootstrap.log_routes)?;
    let cert_service_token_value = get_cert_service_token()?;
    let tls_config = mazbri_tls::TlsConfig {
        cert_service_url: bootstrap.cert_service.base().to_owned(),
        service_identity: service_name.clone(),
        cert_service_token: cert_service_token_value,
        ..Default::default()
    };
    info!(
        "TLS 配置已从 bootstrap 加载: service_identity={}",
        tls_config.service_identity
    );
    let config = GatewayConfig::load_from_config_center(&bootstrap).await?;
    config.validate()?;
    let admin_handle = start_simple_admin_server(&service_name, &config.admin)?;
    let admin_state = admin_handle.as_ref().map(|h| h.state().clone());
    let _log_guard = init_tracing_with_routes(&bootstrap.tracing, &service_name, &log_routes)?;
    info!("Mazbri API Gateway starting...");
    info!("Configuration loaded from config center");
    info!("Server configuration: {:?}", config.server);
    if config.server.graceful_shutdown_timeout_secs > 15 {
        tracing::warn!(
            graceful_shutdown_timeout_secs = config.server.graceful_shutdown_timeout_secs,
            "server.graceful_shutdown_timeout_secs exceeds 15s; total shutdown drain (including 8s billing flush) may exceed container 25s stop_grace_period"
        );
    }
    config.ssrf.log_startup("mazbri-gateway");
    register_all_metrics()?;
    mazbri_core::metrics::init_service_metrics("mazbri-gateway");
    let (cert, cert_handle, renewal_task, tls_ca_cert) =
        init_gateway_mtls(&tls_config, admin_handle.as_ref()).await?;
    let db = create_pool(&config.database, None).await?;
    if let Some(ref handle) = admin_handle {
        handle.set_db_pool(Arc::clone(&db));
    }
    info!("Connected to database");
    let jwt_manager = JwtKeyManager::new(Arc::clone(&db), "mazbri-gateway-v1");
    let jwt_secret = jwt_manager
        .get_jwt_secret()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to load JWT secret from database: {e}"))?;
    info!("JWT secret loaded from database (HKDF derived)");
    info!("Using log-based request logging (tracing output)");
    let service_health_cache = Some(init_service_health_cache(
        &bootstrap,
        &tls_config.cert_service_token,
    ));
    let (bg_shutdown_tx, bg_shutdown_rx) = tokio::sync::watch::channel(false);
    let (app, runtime_handles) = Box::pin(router::create_router(router::RouterInit {
        service_name: service_name.clone(),
        config: config.clone(),
        db,
        tls_ca_cert,
        client_cert: cert,
        cert_handle: cert_handle.clone(),
        tls_config: &tls_config,
        jwt_secret,
        admin_state: admin_state.clone(),
        service_health_cache,
        shutdown_rx: bg_shutdown_rx,
    }))
    .await?;
    let registry = start_registry(
        &bootstrap,
        service,
        &service_name,
        &config,
        cert_handle,
        &tls_config,
    )
    .await?;
    serve_with_graceful_drain(
        &config.server,
        app,
        admin_state,
        service_name,
        ShutdownHandles {
            registry,
            renewal_task,
            bg_shutdown_tx,
            callback_worker: runtime_handles.callback_worker,
            balance_cache: runtime_handles.balance_cache,
            payload_archive_worker: runtime_handles.payload_archive_worker,
        },
    )
    .await
}

struct ShutdownHandles {
    registry: Option<Arc<ConfigCenterRegistry>>,
    renewal_task: mazbri_tls::RenewalTaskHandle,
    bg_shutdown_tx: tokio::sync::watch::Sender<bool>,
    callback_worker: router::CallbackWorkerRuntimeHandle,
    balance_cache: Option<balance_cache::SharedBalancePrecheckCache>,
    payload_archive_worker: Option<gateway::payload_archive::PayloadArchiveWorkerHandle>,
}

async fn serve_with_graceful_drain(
    server_config: &mazbri_core::ServerConfig,
    app: axum::Router,
    admin_state: Option<Arc<mazbri_admin::AdminState>>,
    service_name: String,
    shutdown: ShutdownHandles,
) -> Result<()> {
    let ShutdownHandles {
        registry,
        renewal_task,
        bg_shutdown_tx,
        callback_worker,
        balance_cache,
        payload_archive_worker,
    } = shutdown;
    let (addr, listener, mut configure) = bind_listener(server_config)?;
    if let Some(ref state) = admin_state {
        state.set_ready(true);
        info!("Service marked as ready");
    }
    set_rpc_ready(&service_name, true);
    info!("Server listening on {}", addr);
    let shutdown_timeout = server_config.graceful_shutdown_timeout();
    let mut http_builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    http_builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .keep_alive(server_config.http1_keep_alive);
    http_builder
        .http2()
        .timer(hyper_util::rt::TokioTimer::new());
    if let Some(timeout) = server_config.http1_header_read_timeout() {
        http_builder.http1().header_read_timeout(timeout);
    }
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut make_service = app.into_make_service_with_connect_info::<SocketAddr>();
    let shutdown_signal = wait_for_gateway_shutdown_signal();
    tokio::pin!(shutdown_signal);
    loop {
        tokio::select! {
            () = &mut shutdown_signal => {
                let _ = bg_shutdown_tx.send(true);
                if let Some(ref state) = admin_state {
                    state.set_ready(false);
                }
                set_rpc_ready(&service_name, false);
                info!("Gateway marked not ready; stopping listener accept and draining connections");
                break;
            }
            accepted = listener.accept() => {
                let (mut stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(error = %err, "TCP accept error");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                };
                configure(&mut stream);
                let Ok(tower_service) = tower::Service::call(&mut make_service, peer_addr).await;
                let hyper_service = hyper_util::service::TowerToHyperService::new(tower_service);
                let io = hyper_util::rt::TokioIo::new(stream);
                let conn = http_builder.serve_connection_with_upgrades(io, hyper_service);
                let fut = graceful.watch(conn.into_owned());
                tokio::spawn(async move {
                    if let Err(err) = fut.await {
                        tracing::debug!(error = %err, "HTTP connection terminated");
                    }
                });
            }
        }
    }
    info!(
        timeout_secs = shutdown_timeout.as_secs(),
        "Draining in-flight HTTP requests before billing flush"
    );
    if tokio::time::timeout(shutdown_timeout, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = shutdown_timeout.as_secs(),
            "In-flight HTTP connection drain timed out; proceeding to billing flush"
        );
    }
    // Server no longer accepts or serves requests: flush post-response billing events, L2 balance deltas, queued access logs, and payload archive batches.
    drain_gateway_runtime(
        registry,
        renewal_task,
        callback_worker,
        balance_cache,
        payload_archive_worker,
    )
    .await;
    Ok(())
}

async fn drain_gateway_runtime(
    registry: Option<Arc<ConfigCenterRegistry>>,
    renewal_task: mazbri_tls::RenewalTaskHandle,
    callback_worker: router::CallbackWorkerRuntimeHandle,
    balance_cache: Option<balance_cache::SharedBalancePrecheckCache>,
    payload_archive_worker: Option<gateway::payload_archive::PayloadArchiveWorkerHandle>,
) {
    // Keep (graceful_shutdown_timeout + billing/L2/log/archive drain + callback join) below container 25s stop_grace_period.
    gateway::post_response::drain_on_shutdown(USAGE_CHARGE_DRAIN_TIMEOUT).await;
    tokio::join!(
        async {
            if let Some(ref cache) = balance_cache {
                cache.flush_on_shutdown(BALANCE_CACHE_FLUSH_TIMEOUT).await;
            }
        },
        gateway::access_log::drain_pending_logs(ACCESS_LOG_DRAIN_TIMEOUT),
        async {
            if let Some(handle) = payload_archive_worker {
                handle
                    .shutdown_and_drain(PAYLOAD_ARCHIVE_DRAIN_TIMEOUT)
                    .await;
            }
        },
    );
    callback_worker
        .join_with_timeout(CALLBACK_WORKER_JOIN_TIMEOUT)
        .await;
    if let Some(ref reg) = registry
        && let Err(e) = reg.shutdown().await
    {
        tracing::warn!("注册中心关闭失败: {}", e);
    }
    renewal_task.shutdown().await;
    info!("Graceful shutdown complete");
}

/// Upper bound for flushing deferred usage charges at shutdown.
const USAGE_CHARGE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
/// Upper bound for flushing pending L2 Redis balance deltas at shutdown.
const BALANCE_CACHE_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Upper bound for draining pending asynchronous gateway access log snapshots at shutdown.
const ACCESS_LOG_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Upper bound for flushing queued payload archive batches to Redpanda at shutdown.
const PAYLOAD_ARCHIVE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Upper bound for joining the isolated callback worker runtime thread at shutdown.
const CALLBACK_WORKER_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

async fn init_gateway_mtls(
    tls_config: &mazbri_tls::TlsConfig,
    admin_handle: Option<&mazbri_service::SimpleAdminHandle>,
) -> Result<(
    mazbri_tls::ManagedCertificate,
    mazbri_tls::ManagedCertHandle,
    mazbri_tls::RenewalTaskHandle,
    String,
)> {
    info!("Initializing mTLS for Gateway...");
    let cert_manager = mazbri_tls::CertManager::new(tls_config.clone());
    let cert = cert_manager
        .initialize()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to initialize TLS certificate: {e}"))?;
    let cert_handle = cert_manager.cert_handle();
    if let Some(handle) = admin_handle {
        handle.set_cert_handle(cert_handle.clone());
    }
    let renewal_task = cert_manager.spawn_renewal_task_managed();
    info!(
        service_identity = %tls_config.service_identity,
        subject = %cert.subject,
        expires_at = %cert.expires_at,
        "mTLS initialized successfully"
    );
    let tls_ca_cert = cert.ca_cert_pem.clone();
    Ok((cert, cert_handle, renewal_task, tls_ca_cert))
}

fn init_service_health_cache(
    bootstrap: &PureBootstrap,
    cert_service_token: &str,
) -> service_health_cache::ServiceHealthCache {
    info!("Service health cache enabled with dynamic registry monitoring (interval 15s)");
    let cache = service_health_cache::ServiceHealthCache::new();
    let cert_url = bootstrap.cert_service.base().to_owned();
    let _handle = cache
        .clone()
        .spawn_dynamic(cert_url, cert_service_token.to_owned());
    cache
}

async fn wait_for_gateway_shutdown_signal() {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => { info!("Received Ctrl+C"); }
        () = mazbri_service::wait_for_termination_signal() => {
            info!("Received termination signal");
        }
    }
}

fn register_all_metrics() -> Result<()> {
    register_metrics()?;
    register_crypto_metrics()?;
    register_proxy_metrics()?;
    register_local_ratelimit_metrics()?;
    crate::route_reload::register_route_reload_metrics()?;
    mazbri_auth::register_auth_metrics()?;
    register_log_writer_metrics()?;
    set_rpc_ready("mazbri-gateway", false);
    Ok(())
}

async fn start_registry(
    bootstrap: &PureBootstrap,
    service: mazbri_core::ServiceName,
    service_name: &str,
    config: &GatewayConfig,
    cert_handle: mazbri_tls::ManagedCertHandle,
    tls_config: &mazbri_tls::TlsConfig,
) -> Result<Option<Arc<ConfigCenterRegistry>>> {
    let registry = if let Some(ref registration) = bootstrap.registration {
        if registration.enabled {
            let token = get_cert_service_token()?;
            let http_client = Arc::new(
                HttpConfigClientBuilder::new(service_name, bootstrap.cert_service.base(), token)
                    .heartbeat_interval(std::time::Duration::from_secs(
                        registration.heartbeat_interval_secs,
                    ))
                    .build()
                    .await?,
            );
            let handler = registry_handler::create_gateway_config_handler();
            let metadata = registration.to_service_metadata(
                service,
                config.server.port,
                config.admin_health(),
            );
            let cert_client = Arc::new(mazbri_tls::CertClient::new(
                &tls_config.cert_service_url,
                &tls_config.cert_service_token,
            ));
            let registry = Arc::new(
                ConfigCenterRegistry::new(http_client, handler as Arc<dyn ConfigHandler>, metadata)
                    .with_revocation_sync(cert_handle, cert_client),
            );
            registry
                .register(&registry.metadata())
                .await
                .map_err(|e| anyhow::anyhow!("节点注册失败: {e}"))?;
            registry
                .start()
                .await
                .map_err(|e| anyhow::anyhow!("注册中心启动失败: {e}"))?;
            info!("节点注册成功，心跳已启动");
            Some(registry)
        } else {
            info!("注册中心未启用 (registration.enabled=false)");
            None
        }
    } else {
        None
    };
    Ok(registry)
}

/// 绑定监听地址，返回地址、监听器与「接入连接时」设置 NODELAY/keepalive 的回调。
fn bind_listener(
    server: &mazbri_core::ServerConfig,
) -> Result<(
    SocketAddr,
    tokio::net::TcpListener,
    impl FnMut(&mut tokio::net::TcpStream) + Send + 'static,
)> {
    let addr = server.socket_addr()?;
    let listen_backlog = server.listen_backlog();
    let listener = mazbri_core::net::bind_tcp_listener(addr, listen_backlog)?;
    let tcp_nodelay = server.tcp_nodelay;
    let tcp_keepalive = server.tcp_keepalive();
    let configure = move |stream: &mut tokio::net::TcpStream| {
        if tcp_nodelay && let Err(err) = stream.set_nodelay(true) {
            tracing::debug!(error = %err, "failed to set TCP_NODELAY on accepted connection");
        }
        if let Some(keepalive) = tcp_keepalive
            && let Err(err) = apply_tcp_keepalive(stream, keepalive)
        {
            tracing::debug!(error = %err, "failed to set TCP keepalive on accepted connection");
        }
    };
    info!(
        tcp_nodelay,
        tcp_keepalive_secs = server.tcp_keepalive_secs,
        http1_keep_alive = server.http1_keep_alive,
        http1_header_read_timeout_secs = server.http1_header_read_timeout_secs,
        max_connections = server.max_connections,
        listen_backlog,
        "TCP accept and HTTP/1 connection options configured"
    );
    Ok((addr, listener, configure))
}

fn apply_tcp_keepalive(
    stream: &tokio::net::TcpStream,
    idle: std::time::Duration,
) -> std::io::Result<()> {
    use socket2::{SockRef, TcpKeepalive};
    let sock = SockRef::from(stream);
    // with_time is portable; interval requires broader platform support on socket2 0.5.
    let keepalive = TcpKeepalive::new().with_time(idle);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let keepalive = keepalive.with_interval(idle);
    sock.set_tcp_keepalive(&keepalive)
}

/// Process-wide allocator: mimalloc (per-thread free lists, no shared arena
/// lock). With glibc malloc all tokio workers convoyed on the arena lock
/// (`__lll_lock_wait_private` from `free`) for 50-73ms under 400 QPS.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
