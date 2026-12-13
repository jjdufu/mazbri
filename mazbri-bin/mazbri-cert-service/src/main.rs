use anyhow::Result;
use chrono::Utc;
use mazbri_cert_service::auth::AuthState;
use mazbri_cert_service::base_authorization;
use mazbri_cert_service::config::CertAppConfig;
use mazbri_cert_service::config_center::ConfigRepository;
use mazbri_cert_service::db::{CertificateRepository, RevocationCache};
use mazbri_cert_service::handlers::certificate::common::{
    update_certificate_inventory_metrics, validate_validity_days,
};
use mazbri_cert_service::node_registry::NodeRegistryRepository;
use mazbri_cert_service::san::{EnvSource, SanPolicy};
use mazbri_cert_service::server;
use mazbri_cert_service::token::TokenTable;
use mazbri_core::ServiceName;
use mazbri_core::config::{ValidateConfig, build_log_routes, load_toml};
use mazbri_core::crypto::tenant_key::RootProtectionMaterialBundle;
use mazbri_core::init_tracing_with_routes;
use mazbri_core::metrics::set_rpc_ready;
use mazbri_service::{CancellationToken, start_simple_admin_server};
use parking_lot::Mutex;
use sqlx::{PgPool, Postgres, pool::PoolConnection};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tracing::info;

async fn sync_authorization_expiry(
    repo: &Arc<CertificateRepository>,
    _base_authorization: &Arc<base_authorization::BaseAuthorizationState>,
    root_material_cache: Option<&Arc<Mutex<Option<RootProtectionMaterialBundle>>>>,
) {
    let pool = repo.get_pool();
    if let Err(error) = mazbri_cert_service::license_service::sync_runtime(pool, Utc::now()).await {
        tracing::warn!("Failed to sync commercial license runtime: {}", error);
    }
    let _ = root_material_cache;
}

fn spawn_inventory_metrics(
    repo: Arc<CertificateRepository>,
    revocation_cache: Arc<RevocationCache>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            update_certificate_inventory_metrics(&repo).await;
            if let Err(err) = revocation_cache.refresh(&repo).await {
                tracing::warn!(error = %err, "定时刷新吊销序列号快照失败");
            }
        }
    });
}

fn spawn_node_cleanup(node_repo: Arc<NodeRegistryRepository>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(120));
        loop {
            interval.tick().await;
            match node_repo.cleanup_offline().await {
                Ok(count) if count > 0 => {
                    info!(deleted_count = count, "已清理离线节点");
                }
                Err(e) => {
                    tracing::error!("清理离线节点失败: {}", e);
                }
                _ => {}
            }
        }
    })
}

fn spawn_authorization_sync(state: &server::AppState) -> tokio::task::JoinHandle<()> {
    let sync_repo = state.repo.clone();
    let sync_base_authorization = state.base_authorization.clone();
    let sync_root_material_cache = state.root_material_cache.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            sync_authorization_expiry(
                &sync_repo,
                &sync_base_authorization,
                Some(&sync_root_material_cache),
            )
            .await;
        }
    })
}

const CERT_AUTO_RENEWAL_LOCK_KEY: i64 = 0x6D7A_6272_6372_6E31;

struct AutoRenewalLockSession {
    conn: PoolConnection<Postgres>,
    released: bool,
}

impl Drop for AutoRenewalLockSession {
    fn drop(&mut self) {
        if !self.released {
            self.conn.close_on_drop();
        }
    }
}

impl AutoRenewalLockSession {
    async fn try_acquire(pool: &PgPool) -> Result<Option<Self>, sqlx::Error> {
        let mut conn = pool.acquire().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(CERT_AUTO_RENEWAL_LOCK_KEY)
            .fetch_one(&mut *conn)
            .await?;
        if !acquired {
            drop(conn);
            return Ok(None);
        }
        Ok(Some(Self {
            conn,
            released: false,
        }))
    }

    async fn release(mut self) {
        let unlocked: Result<bool, sqlx::Error> =
            sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
                .bind(CERT_AUTO_RENEWAL_LOCK_KEY)
                .fetch_one(&mut *self.conn)
                .await;
        if matches!(unlocked, Ok(true)) {
            self.released = true;
        }
    }
}

async fn run_auto_renewal_patrol_once(
    repo: &Arc<CertificateRepository>,
    base_authorization: &Arc<base_authorization::BaseAuthorizationState>,
    san_policy: &Arc<SanPolicy>,
    shutdown: &CancellationToken,
) {
    let Ok(ca_manager) = base_authorization.require_issuance().await else {
        return;
    };
    let lock = match AutoRenewalLockSession::try_acquire(repo.get_pool()).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(error = %err, "获取证书自动续期巡检咨询锁失败");
            return;
        }
    };
    let due_certs = match repo.list_due_auto_renewal_certificates().await {
        Ok(certs) => certs,
        Err(err) => {
            tracing::warn!(error = %err, "查询待自动续期证书失败");
            lock.release().await;
            return;
        }
    };
    let mut renewed_count = 0usize;
    for due in due_certs {
        if shutdown.is_cancelled() {
            break;
        }
        let Ok(dns_names) = san_policy.sans_for_subject(&due.subject) else {
            continue;
        };
        let Ok(validity_delta) = validate_validity_days(i64::from(due.validity_days), None) else {
            tracing::warn!(
                cert_id = %due.id,
                subject = %due.subject,
                validity_days = due.validity_days,
                "证书自动续期有效期配置非法，跳过本次续签"
            );
            continue;
        };
        let now = Utc::now();
        let Some(desired_expires_at) = now.checked_add_signed(validity_delta) else {
            continue;
        };
        let expires_at = if let Some(ca_expires_at) = ca_manager.ca_expires_at() {
            if ca_expires_at <= now {
                tracing::warn!("CA 证书已过期，暂停后台自动续期巡检");
                break;
            }
            desired_expires_at.min(ca_expires_at)
        } else {
            desired_expires_at
        };
        let (cert_pem, key_encrypted) =
            match ca_manager.issue_certificate_until(&due.subject, &dns_names, now, expires_at) {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(
                        cert_id = %due.id,
                        subject = %due.subject,
                        error = %err,
                        "后台自动续期签发证书失败"
                    );
                    continue;
                }
            };
        match repo
            .renew_certificate_tx(
                due.id,
                now,
                &cert_pem,
                &key_encrypted,
                expires_at,
                &dns_names,
            )
            .await
        {
            Ok(record) => {
                renewed_count += 1;
                info!(
                    cert_id = %record.id,
                    subject = %record.subject,
                    expires_at = %record.expires_at,
                    "后台自动续期巡检已完成证书续签"
                );
            }
            Err(err) => {
                tracing::warn!(
                    cert_id = %due.id,
                    subject = %due.subject,
                    error = %err,
                    "后台自动续期落库失败"
                );
            }
        }
    }
    lock.release().await;
    if renewed_count > 0 {
        update_certificate_inventory_metrics(repo).await;
    }
}

fn spawn_auto_renewal_patrol(
    state: &server::AppState,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let repo = state.repo.clone();
    let base_authorization = state.base_authorization.clone();
    let san_policy = state.san_policy.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    info!("证书自动续期巡检任务收到停机信号");
                    break;
                }
                _ = interval.tick() => {
                    run_auto_renewal_patrol_once(&repo, &base_authorization, &san_policy, &shutdown).await;
                }
            }
        }
    })
}

/// 提供 HTTP 服务直到收到终止信号（`SIGINT` / `SIGTERM`），然后停止后台任务。
async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    cleanup_handle: tokio::task::JoinHandle<()>,
    sync_handle: tokio::task::JoinHandle<()>,
    auto_renewal_handle: tokio::task::JoinHandle<()>,
    shutdown_token: CancellationToken,
) -> Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        mazbri_service::wait_for_termination_signal().await;
        shutdown_token.cancel();
        cleanup_handle.abort();
        sync_handle.abort();
        info!("已发送关闭信号给后台任务");
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(5), cleanup_handle).await;
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(5), sync_handle).await;
        let _ =
            tokio::time::timeout(tokio::time::Duration::from_secs(5), auto_renewal_handle).await;
    })
    .await?;
    Ok(())
}

fn load_cert_config() -> Result<CertAppConfig> {
    let bootstrap_path = mazbri_core::config::resolve_bootstrap_path_mandatory()?;
    let mut config: CertAppConfig = load_toml(&bootstrap_path)?;
    if config.service_name.name() != ServiceName::Cert {
        anyhow::bail!(
            "service_name 必须为 {}（当前 {}）",
            ServiceName::Cert.as_str(),
            config.service_name.as_str()
        );
    }
    config.cert.key_password = None;
    config.validate()?;
    Ok(config)
}

fn register_cert_metrics() -> Result<()> {
    mazbri_core::register_metrics()
        .map_err(|e| anyhow::anyhow!("Failed to register core HTTP metrics: {e}"))?;
    mazbri_tls::register_cert_metrics()?;
    mazbri_cert_service::token::register_token_scope_metrics()?;
    mazbri_cert_service::license_metrics::register_license_metrics()?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-cert");
    if let Some(code) = mazbri_cert_service::tool::maybe_run().await {
        std::process::exit(code);
    }
    let config_dir = Path::new(".");
    let config = load_cert_config()?;
    let service_name = config.service_name.as_str().to_owned();
    let log_routes = build_log_routes(&config.log_routes)?;
    let tokens = Arc::new(TokenTable::from_env()?);
    let admin_handle = start_simple_admin_server(&service_name, &config.admin)?;
    let _log_guard = init_tracing_with_routes(&config.tracing, &service_name, &log_routes)?;
    if !config.auth.static_tokens.is_empty() {
        tracing::warn!("[auth].static_tokens 已废弃，忽略");
    }
    warn_on_mode_combination(&config);
    register_cert_metrics()?;
    info!(host = %config.server.host, port = %config.server.port, "Mazbri 证书服务启动中...");
    let db = mazbri_core::create_pool(&config.database, Some(config_dir)).await?;
    if let Some(ref handle) = admin_handle {
        handle.set_db_pool(Arc::clone(&db));
    }
    let repo = Arc::new(CertificateRepository::new(db.clone()));
    let revocation_cache = Arc::new(RevocationCache::new());
    if let Err(err) = revocation_cache.refresh(&repo).await {
        tracing::warn!(error = %err, "启动加载吊销序列号快照失败");
    }
    update_certificate_inventory_metrics(&repo).await;
    spawn_inventory_metrics(repo.clone(), revocation_cache.clone());
    if let Some(ref handle) = admin_handle {
        handle.set_ready(true);
        set_rpc_ready(&service_name, true);
        info!("Service marked as ready for authorization import");
    }
    let auth_state = Arc::new(AuthState::new(tokens.clone(), config.auth.scope_mode));
    let base_authorization = Arc::new(base_authorization::BaseAuthorizationState::new(
        repo.clone(),
    ));
    let node_repo = Arc::new(NodeRegistryRepository::new(db.clone()));
    let config_repo = Arc::new(ConfigRepository::new(db.clone()));
    let san_policy = Arc::new(SanPolicy::from_config(&config.san, &EnvSource)?);
    let cleanup_handle = spawn_node_cleanup(node_repo.clone());
    sync_authorization_expiry(&repo, &base_authorization, None).await;
    if let Err(error) = base_authorization
        .restore_active_package_if_needed(repo.get_pool())
        .await
    {
        tracing::warn!(
            "Failed to restore commercial base authorization runtime from database snapshot: {}",
            error
        );
    }
    let (audit, audit_handle) = mazbri_cert_service::audit::CertAudit::start(
        &config.audit,
        Path::new(&config.tracing.log_dir),
        Some(config_dir),
        tokens,
    )?;
    let state = server::AppState {
        base_authorization,
        auth_state,
        repo,
        revocation_cache,
        node_repo,
        config_repo,
        san_policy,
        root_material_cache: Arc::new(Mutex::new(None)),
        root_material_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        audit,
    };
    if let Err(error) = state.current_root_material_bundle().await {
        tracing::warn!(error = % error, "Root material cache warmup failed");
    }
    let app = server::create_app(state.clone());
    let addr = config.server.socket_addr()?;
    let listen_backlog = config.server.listen_backlog();
    let listener = mazbri_core::net::bind_tcp_listener(addr, listen_backlog)?;
    info!(listen_backlog, "证书服务监听于 {}", addr);
    let sync_handle = spawn_authorization_sync(&state);
    let shutdown_token = CancellationToken::new();
    let auto_renewal_handle = spawn_auto_renewal_patrol(&state, shutdown_token.clone());
    serve_until_shutdown(
        listener,
        app,
        cleanup_handle,
        sync_handle,
        auto_renewal_handle,
        shutdown_token,
    )
    .await?;
    if let Some(handle) = audit_handle {
        handle
            .shutdown(std::time::Duration::from_secs(
                config.audit.shutdown_drain_secs,
            ))
            .await;
    }
    info!("证书服务关闭完成");
    Ok(())
}

/// `[audit] actor_mode` 与 `[auth] scope_mode` 相互独立，四种组合都安全；
/// strict + audit 时提示路由级权限仍只是观察模式。
fn warn_on_mode_combination(config: &CertAppConfig) {
    if config.audit.actor_mode == mazbri_cert_service::audit::ActorMode::Strict
        && config.auth.scope_mode == mazbri_cert_service::token::ScopeMode::Audit
    {
        // 这一组合是安全的（服务不带声明续期时归属校验强制按 enforce 执行），只是提示：
        // 路由级权限表仍处于观察模式，越权访问只告警不拒绝。
        tracing::warn!(
            "[audit] actor_mode = \"strict\" 而 [auth] scope_mode = \"audit\"：mgmt-only 路由要求有效操作人声明，其余路由的服务权限仍只告警；确认无越权告警后请改为 enforce"
        );
    }
}
