use crate::tarpc_service::AuthTarpcService;
use anyhow::Result;
use mazbri_rpc::auth::AuthService;
use mazbri_tls::TlsAcceptor;
use sqlx::PgPool;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tracing::{debug, info, warn};

const STARTUP_WARM_TIMEOUT: Duration = Duration::from_secs(5);
const PERIODIC_REFRESH_INTERVAL: Duration = Duration::from_secs(150);
const RETRY_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(30);

pub struct PlatformListen {
    pub pool: Arc<PgPool>,
    pub database: mazbri_core::DatabaseConfig,
    pub config_watch: mazbri_core::config_watch::ConfigWatchConfig,
}

fn spawn_warmup_retry<F, Fut>(
    label: &'static str,
    shutdown_token: mazbri_service::CancellationToken,
    op: F,
) where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<usize, String>> + Send + 'static,
{
    tokio::spawn(async move {
        let mut attempt: u32 = 0;
        loop {
            let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
            let delay = RETRY_BACKOFF_INITIAL
                .saturating_mul(factor)
                .min(RETRY_BACKOFF_MAX);
            tokio::select! {
                () = shutdown_token.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            match op().await {
                Ok(count) => {
                    info!(
                        cache = label,
                        count,
                        attempts = attempt + 1,
                        "Auth cache background warmup retry succeeded"
                    );
                    return;
                }
                Err(error) => {
                    attempt = attempt.saturating_add(1);
                    warn!(
                        cache = label,
                        attempt,
                        error = %error,
                        "Auth cache background warmup retry failed; continuing backoff"
                    );
                }
            }
        }
    });
}

/// 启动期并发预热全量租户安全快照与活跃 HMAC 凭证摘要（5s 预算，失败转后台指数退避重试，不 fail-fast）。
pub async fn warm_startup_caches(
    service: &AuthTarpcService,
    shutdown_token: &mazbri_service::CancellationToken,
) {
    let tenant_security = service.tenant_security();
    let validator = service.api_key_validator();
    let (tenants_raw, creds_raw) = tokio::join!(
        tokio::time::timeout(STARTUP_WARM_TIMEOUT, tenant_security.warm_all_tenants()),
        tokio::time::timeout(STARTUP_WARM_TIMEOUT, validator.warm_credentials()),
    );

    let tenants_res = match tenants_raw {
        Ok(res) => res,
        Err(_) => Err(format!(
            "timed out after {}s",
            STARTUP_WARM_TIMEOUT.as_secs()
        )),
    };
    let creds_res = match creds_raw {
        Ok(res) => res,
        Err(_) => Err(format!(
            "timed out after {}s",
            STARTUP_WARM_TIMEOUT.as_secs()
        )),
    };

    if let (Ok(tenants), Ok(credentials)) = (&tenants_res, &creds_res) {
        info!(tenants, credentials, "Auth startup cache warmup completed");
    } else {
        match tenants_res {
            Ok(tenants) => info!(tenants, "Auth startup tenant security cache warmed"),
            Err(error) => {
                warn!(
                    error = %error,
                    "Auth startup tenant security cache warmup failed; spawning background retry"
                );
                let ts = tenant_security.clone();
                spawn_warmup_retry("tenant-security", shutdown_token.clone(), move || {
                    let ts = ts.clone();
                    async move { ts.warm_all_tenants().await }
                });
            }
        }
        match creds_res {
            Ok(credentials) => info!(credentials, "Auth startup credential cache warmed"),
            Err(error) => {
                warn!(
                    error = %error,
                    "Auth startup credential cache warmup failed; spawning background retry"
                );
                let v = Arc::clone(&validator);
                spawn_warmup_retry("credentials", shutdown_token.clone(), move || {
                    let v = Arc::clone(&v);
                    async move { v.warm_credentials().await }
                });
            }
        }
    }
}

/// 启动每 150s 周期后台原地刷新任务（绑定优雅停机，失败保留现有缓存）。
pub fn spawn_periodic_cache_refresh(
    service: &AuthTarpcService,
    shutdown_token: mazbri_service::CancellationToken,
) {
    let tenant_security = service.tenant_security();
    let validator = service.api_key_validator();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PERIODIC_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate first tick because startup already warmed both caches.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let (tenants_res, creds_res) = tokio::join!(
                        tenant_security.warm_all_tenants(),
                        validator.warm_credentials(),
                    );
                    match tenants_res {
                        Ok(tenants) => debug!(tenants, "Periodic tenant security cache refresh succeeded"),
                        Err(error) => warn!(
                            error = %error,
                            "Periodic tenant security cache refresh failed; retaining existing entries"
                        ),
                    }
                    match creds_res {
                        Ok(credentials) => debug!(credentials, "Periodic API key credential cache refresh succeeded"),
                        Err(error) => warn!(
                            error = %error,
                            "Periodic API key credential cache refresh failed; retaining existing entries"
                        ),
                    }
                }
                () = shutdown_token.cancelled() => break,
            }
        }
    });
    info!(
        interval_secs = PERIODIC_REFRESH_INTERVAL.as_secs(),
        "Periodic auth tenant & credential cache refresh task started"
    );
}

/// 启动可失败重试的平台库配置版本监听（原地刷新优先，失败按版本去重 fail-closed 清空并退避重试）。
pub fn spawn_config_watches(service: &AuthTarpcService, platform: PlatformListen) {
    let platform_pool = (*platform.pool).clone();
    let platform_db_cfg = platform.database;
    let config_watch = platform.config_watch;

    spawn_whitelist_config_watch(
        service,
        platform_pool.clone(),
        platform_db_cfg.clone(),
        config_watch.clone(),
    );
    spawn_api_key_config_watch(service, platform_pool, platform_db_cfg, config_watch);
}

fn spawn_whitelist_config_watch(
    service: &AuthTarpcService,
    platform_pool: PgPool,
    platform_db_cfg: mazbri_core::DatabaseConfig,
    config_watch: mazbri_core::config_watch::ConfigWatchConfig,
) {
    let whitelist_security = service.tenant_security();
    let whitelist_last_invalidated = Arc::new(Mutex::new(None::<i64>));
    mazbri_core::config_watch::spawn_config_watch_fallible(
        platform_pool,
        platform_db_cfg,
        config_watch,
        mazbri_core::config_watch::AUTH_WHITELIST_VERSION_KEY,
        "auth-whitelist",
        move |version| {
            let tenant_security = whitelist_security.clone();
            let last_invalidated = Arc::clone(&whitelist_last_invalidated);
            async move {
                match tenant_security.warm_all_tenants().await {
                    Ok(tenants) => {
                        debug!(
                            version,
                            tenants,
                            "Auth whitelist config watch refreshed tenant security cache in place"
                        );
                        true
                    }
                    Err(error) => {
                        let should_invalidate = {
                            let mut guard = last_invalidated
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            if *guard == Some(version) {
                                false
                            } else {
                                *guard = Some(version);
                                true
                            }
                        };
                        if should_invalidate {
                            tenant_security.invalidate_all();
                        }
                        warn!(
                            version,
                            invalidated = should_invalidate,
                            error = %error,
                            "Auth whitelist tenant security warm failed; scheduling backoff retry"
                        );
                        false
                    }
                }
            }
        },
    );
    info!("IP whitelist fallible config watch started");
}

fn spawn_api_key_config_watch(
    service: &AuthTarpcService,
    platform_pool: PgPool,
    platform_db_cfg: mazbri_core::DatabaseConfig,
    config_watch: mazbri_core::config_watch::ConfigWatchConfig,
) {
    let validator = service.api_key_validator();
    let api_key_security = service.tenant_security();
    let watch_state = Arc::new(Mutex::new((None::<i64>, None::<i64>, None::<i64>)));
    mazbri_core::config_watch::spawn_config_watch_fallible(
        platform_pool,
        platform_db_cfg,
        config_watch,
        mazbri_core::config_watch::AUTH_API_KEY_VERSION_KEY,
        "auth-api-key",
        move |version| {
            let validator = Arc::clone(&validator);
            let tenant_security = api_key_security.clone();
            let watch_state = Arc::clone(&watch_state);
            async move {
                let should_clear_argon2 = {
                    let mut guard = watch_state.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.0 == Some(version) {
                        false
                    } else {
                        guard.0 = Some(version);
                        true
                    }
                };
                if should_clear_argon2 {
                    validator.invalidate_all_validation_cache();
                }

                let (creds_res, tenants_res) = tokio::join!(
                    validator.warm_credentials(),
                    tenant_security.warm_all_tenants(),
                );

                let creds_ok = match creds_res {
                    Ok(credentials) => {
                        debug!(
                            version,
                            credentials,
                            "Auth API key config watch refreshed credential cache in place"
                        );
                        true
                    }
                    Err(error) => {
                        let should_invalidate = {
                            let mut guard =
                                watch_state.lock().unwrap_or_else(PoisonError::into_inner);
                            if guard.1 == Some(version) {
                                false
                            } else {
                                guard.1 = Some(version);
                                true
                            }
                        };
                        if should_invalidate {
                            validator.invalidate_all_credential_cache();
                        }
                        warn!(
                            version,
                            invalidated = should_invalidate,
                            error = %error,
                            "Auth API key credential cache warm failed; scheduling backoff retry"
                        );
                        false
                    }
                };

                let tenants_ok = match tenants_res {
                    Ok(tenants) => {
                        debug!(
                            version,
                            tenants,
                            "Auth API key config watch refreshed tenant security cache in place"
                        );
                        true
                    }
                    Err(error) => {
                        let should_invalidate = {
                            let mut guard =
                                watch_state.lock().unwrap_or_else(PoisonError::into_inner);
                            if guard.2 == Some(version) {
                                false
                            } else {
                                guard.2 = Some(version);
                                true
                            }
                        };
                        if should_invalidate {
                            tenant_security.invalidate_all();
                        }
                        warn!(
                            version,
                            invalidated = should_invalidate,
                            error = %error,
                            "Auth API key tenant security warm failed; scheduling backoff retry"
                        );
                        false
                    }
                };

                creds_ok && tenants_ok
            }
        },
    );
    info!("API key & tenant security fallible config watch started");
}

pub async fn serve(
    addr: SocketAddr,
    service: AuthTarpcService,
    tls_acceptor: Option<TlsAcceptor>,
    max_connections: u32,
    shutdown_token: mazbri_service::CancellationToken,
) -> Result<()> {
    info!(
        "Starting tarpc auth server on {} (max connections: {})",
        addr, max_connections
    );
    let api_key_validator = service.api_key_validator();
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: AuthTarpcService, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    api_key_validator.shutdown().await;
    info!("认证服务关闭完成");
    Ok(())
}
