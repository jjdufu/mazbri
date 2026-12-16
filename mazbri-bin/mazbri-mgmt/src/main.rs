use crate::config::MgmtApiConfig;
use anyhow::Result;
use axum::{
    Router,
    body::Body,
    http::header::{ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE},
    http::{Method, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use mazbri_core::metrics::set_rpc_ready;
use mazbri_core::{
    ServiceName, build_log_routes, create_pool, get_cert_service_token, init_tracing_with_routes,
    load_toml, register_metrics,
};
use mazbri_mgmt::{audit, config, handlers, middleware, proxy};
use mazbri_product::{ProductConfig, ProductService};
use mazbri_service::start_simple_admin_server;
#[cfg(not(mazbri_skip_frontend_embed))]
use rust_embed::RustEmbed;
use std::borrow::Cow;
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowOrigin, CorsLayer},
    limit::RequestBodyLimitLayer,
};
use tracing::info;
#[cfg(not(mazbri_skip_frontend_embed))]
#[derive(RustEmbed)]
#[folder = "$CARGO_MANIFEST_DIR/../../mazbri-web/dist/"]
struct FrontendAssets;
#[cfg(not(mazbri_skip_frontend_embed))]
fn frontend_asset(path: &str) -> Option<Cow<'static, [u8]>> {
    FrontendAssets::get(path).map(|asset| asset.data)
}
#[cfg(mazbri_skip_frontend_embed)]
fn frontend_asset(_path: &str) -> Option<Cow<'static, [u8]>> {
    None
}
const NO_STORE_CACHE_CONTROL: &str = "no-cache, no-store, must-revalidate";
const NO_CACHE_CONTROL: &str = "no-cache";
const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

fn is_static_asset_path(asset_path: &str) -> bool {
    if asset_path.starts_with("assets/") {
        return true;
    }
    Path::new(asset_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            const STATIC_EXTS: &[&str] = &[
                "js",
                "mjs",
                "cjs",
                "css",
                "map",
                "html",
                "htm",
                "ico",
                "png",
                "jpg",
                "jpeg",
                "gif",
                "webp",
                "avif",
                "svg",
                "woff",
                "woff2",
                "ttf",
                "otf",
                "eot",
                "webmanifest",
                "json",
                "xml",
                "txt",
                "wasm",
                "gz",
                "br",
            ];
            STATIC_EXTS
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

fn asset_content_type(asset_path: &str) -> Cow<'static, str> {
    match Path::new(asset_path).extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") => {
            Cow::Borrowed("text/html; charset=utf-8")
        }
        Some(ext) if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") => {
            Cow::Borrowed("text/javascript; charset=utf-8")
        }
        Some(ext) if ext.eq_ignore_ascii_case("css") => Cow::Borrowed("text/css; charset=utf-8"),
        Some(ext) if ext.eq_ignore_ascii_case("webmanifest") => {
            Cow::Borrowed("application/manifest+json; charset=utf-8")
        }
        Some(ext) if ext.eq_ignore_ascii_case("json") => {
            Cow::Borrowed("application/json; charset=utf-8")
        }
        Some(ext) if ext.eq_ignore_ascii_case("svg") => Cow::Borrowed("image/svg+xml"),
        _ => Cow::Owned(
            mime_guess::from_path(asset_path)
                .first_or_octet_stream()
                .as_ref()
                .to_string(),
        ),
    }
}

fn asset_cache_control(asset_path: &str) -> &'static str {
    let is_sw = asset_path.eq_ignore_ascii_case("sw.js")
        || asset_path
            .rsplit_once('/')
            .is_some_and(|(_, file)| file.eq_ignore_ascii_case("sw.js"));
    let is_html = Path::new(asset_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
    if is_sw || is_html {
        NO_STORE_CACHE_CONTROL
    } else if asset_path.starts_with("assets/") {
        IMMUTABLE_CACHE_CONTROL
    } else {
        NO_CACHE_CONTROL
    }
}

fn build_static_response(
    method: &Method,
    status: StatusCode,
    content_type: &str,
    cache_control: &str,
    bytes: Cow<'static, [u8]>,
) -> Response {
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes.into_owned())
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, cache_control)
        .header(CONTENT_LENGTH, len)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn serve_index_html<F>(method: &Method, lookup: &F) -> Response
where
    F: Fn(&str) -> Option<Cow<'static, [u8]>>,
{
    if let Some(index) = lookup("index.html") {
        return build_static_response(
            method,
            StatusCode::OK,
            "text/html; charset=utf-8",
            NO_STORE_CACHE_CONTROL,
            index,
        );
    }
    build_static_response(
        method,
        StatusCode::NOT_FOUND,
        "text/html; charset=utf-8",
        NO_STORE_CACHE_CONTROL,
        Cow::Borrowed(
            br"<!DOCTYPE html><html><head><title>404</title></head><body><h1>404 - Frontend not built</h1><p>Please build the frontend: cd mazbri-web && pnpm build</p></body></html>",
        ),
    )
}

fn resolve_spa_fallback<F>(method: &Method, path: &str, lookup: F) -> Response
where
    F: Fn(&str) -> Option<Cow<'static, [u8]>>,
{
    if path == "/api" || path.starts_with("/api/") {
        return build_static_response(
            method,
            StatusCode::NOT_FOUND,
            "application/json",
            NO_STORE_CACHE_CONTROL,
            Cow::Borrowed(br#"{"error":"Not Found"}"#),
        );
    }
    if *method != Method::GET && *method != Method::HEAD {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(ALLOW, "GET, HEAD")
            .header(CACHE_CONTROL, NO_STORE_CACHE_CONTROL)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }

    let asset_path = path.trim_start_matches('/');
    if asset_path.is_empty() || asset_path.eq_ignore_ascii_case("index.html") {
        return serve_index_html(method, &lookup);
    }

    if asset_path.contains('\\') || asset_path.split('/').any(|seg| seg == "..") {
        return build_static_response(
            method,
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            NO_STORE_CACHE_CONTROL,
            Cow::Borrowed(b"Not Found"),
        );
    }

    if let Some(asset) = lookup(asset_path) {
        let content_type = asset_content_type(asset_path);
        let cache_control = asset_cache_control(asset_path);
        return build_static_response(method, StatusCode::OK, &content_type, cache_control, asset);
    }

    if is_static_asset_path(asset_path) {
        return build_static_response(
            method,
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            NO_STORE_CACHE_CONTROL,
            Cow::Borrowed(b"Not Found"),
        );
    }

    serve_index_html(method, &lookup)
}

async fn spa_fallback(method: Method, uri: Uri) -> Response {
    resolve_spa_fallback(&method, uri.path(), frontend_asset)
}
type PgArc = Arc<sqlx::PgPool>;

/// mgmt 依赖的各业务库连接池（主库除外）。
struct MgmtDatabases {
    auth: PgArc,
    ratelimit: PgArc,
    cache: PgArc,
    billing: PgArc,
    admin: PgArc,
}

async fn connect_mgmt_databases(
    config: &MgmtApiConfig,
    config_dir: &Path,
) -> Result<MgmtDatabases> {
    let auth = create_pool(&config.auth_database, Some(config_dir)).await?;
    info!("Connected to auth database");
    let ratelimit = create_pool(&config.ratelimit_database, Some(config_dir)).await?;
    info!("Connected to ratelimit database");
    let cache = create_pool(&config.cache_database, Some(config_dir)).await?;
    info!("Connected to cache database");
    let billing = create_pool(&config.billing_database, Some(config_dir)).await?;
    info!("Connected to billing database");
    let admin = create_pool(&config.admin_database, Some(config_dir)).await?;
    info!("Connected to admin database");
    Ok(MgmtDatabases {
        auth,
        ratelimit,
        cache,
        billing,
        admin,
    })
}

/// 读取 bootstrap 配置并校验服务名。
fn load_mgmt_config() -> Result<MgmtApiConfig> {
    let bootstrap_path = mazbri_core::config::resolve_bootstrap_path_mandatory()?;
    let config: MgmtApiConfig = load_toml(&bootstrap_path)?;
    if config.service_name.name() != ServiceName::Mgmt {
        anyhow::bail!(
            "service_name 必须为 {}（当前 {}）",
            ServiceName::Mgmt.as_str(),
            config.service_name.as_str()
        );
    }
    Ok(config)
}

async fn connect_redis(config: &MgmtApiConfig) -> Result<Arc<mazbri_core::redis::RedisClient>> {
    let redis = Arc::new(
        mazbri_core::redis::RedisClient::connect_with_config(&config.redis)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to connect to Redis: {e}"))?,
    );
    info!("Connected to Redis");
    Ok(redis)
}

fn build_product_service(db: &PgArc) -> Arc<ProductService> {
    let product_config = ProductConfig::default();
    Arc::new(ProductService::new((**db).clone(), product_config, None))
}

/// 产品详情配置变更时清空产品缓存。
fn spawn_product_detail_watch(
    db: &PgArc,
    config: &MgmtApiConfig,
    product_service: &Arc<ProductService>,
) {
    let product_service_for_watch = product_service.clone();
    mazbri_core::config_watch::spawn_config_watch(
        (**db).clone(),
        config.database.clone(),
        config.config_watch.clone(),
        mazbri_core::config_watch::PRODUCT_DETAIL_VERSION_KEY,
        "mgmt-product-detail",
        move || {
            let product_service = product_service_for_watch.clone();
            async move {
                product_service.clear_cache();
            }
        },
    );
    info!(
        interval_secs = config.config_watch.interval_secs,
        listen_notify = config.config_watch.listen_notify,
        "Product detail config watch started"
    );
}

async fn create_auth_state(
    admin_db: &PgArc,
    redis: &Arc<mazbri_core::redis::RedisClient>,
    password_policy_cache: Arc<mazbri_mgmt::services::PasswordPolicyCache>,
) -> Result<Arc<middleware::auth::AdminAuthState>> {
    let auth_state = Arc::new(
        middleware::auth::create_auth_state_from_db(
            Arc::clone(admin_db),
            Arc::clone(redis),
            password_policy_cache,
        )
        .await
        .map_err(|e| {
            tracing::error!("无法创建认证状态: {}", e);
            anyhow::anyhow!(e)
        })?,
    );
    info!("认证状态已初始化");
    Ok(auth_state)
}

fn create_analytics_client(
    config: &MgmtApiConfig,
) -> Result<Arc<mazbri_mgmt::analytics_client::AnalyticsHttpClient>> {
    let client = mazbri_mgmt::analytics_client::AnalyticsHttpClient::new(&config.analytics)
        .map_err(|e| {
            tracing::error!("Analytics 客户端创建失败: {}", e);
            anyhow::anyhow!("Analytics 客户端创建失败: {e}")
        })?;
    info!("Analytics 客户端已初始化: {}", config.analytics.url);
    Ok(Arc::new(client))
}

fn build_cert_http_client() -> Result<reqwest::Client> {
    mazbri_core::net::build_internal_http_client(
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(5),
    )
    .map_err(|e| anyhow::anyhow!("Cert HTTP 客户端创建失败: {e}"))
}

fn spawn_callback_secret_backfill(
    db: &PgArc,
    cert_http_client: &reqwest::Client,
    cert_service: &Arc<handlers::CertServiceClientCfg>,
) {
    let db = Arc::clone(db);
    let client = cert_http_client.clone();
    let cert_service = Arc::clone(cert_service);
    tokio::spawn(async move {
        let keyring =
            match mazbri_mgmt::services::root_package::ensure_root_material_keyring_for_write_raw(
                &client,
                &cert_service.url,
                &cert_service.token,
            )
            .await
            {
                Ok(kr) => kr,
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        "Skipping startup callback_subscriptions secret backfill (root keyring not writable yet)"
                    );
                    return;
                }
            };
        match mazbri_mgmt::services::callback::backfill_plaintext_subscription_secrets(
            db.as_ref(),
            &keyring,
        )
        .await
        {
            Ok(count) if count > 0 => {
                info!(
                    migrated = count,
                    "Backfilled plaintext callback_subscriptions.secret_key rows to enc:v3:"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to backfill plaintext callback_subscriptions.secret_key rows"
                );
            }
        }
    });
}

/// Background cleanup of old connector runs (retention).
fn spawn_connector_run_cleanup(db: &PgArc, probe: &config::ConnectorProbeConfig) {
    if probe.run_retention_days == 0 {
        return;
    }
    let cleanup_db = db.clone();
    let retention = probe.run_retention_days;
    let interval_secs = probe.cleanup_interval_secs.max(60);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        loop {
            ticker.tick().await;
            match mazbri_mgmt::services::upstream_connector::cleanup_old_runs(
                cleanup_db.as_ref(),
                retention,
            )
            .await
            {
                Ok(n) if n > 0 => {
                    info!(deleted = n, "connector run retention cleanup");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("connector run cleanup failed: {e}"),
            }
        }
    });
}

/// 执行一次定时对账；flagged 时按配置经防 SSRF 安全客户端推送告警 webhook。
async fn run_scheduled_reconciliation(
    billing_db: &sqlx::PgPool,
    analytics: &mazbri_mgmt::analytics_client::AnalyticsHttpClient,
    settings_cache: &mazbri_mgmt::services::BillingReconciliationSettingsCache,
    billing_retention: &mazbri_mgmt::services::BillingRetentionCache,
    audit: &audit::AuditService,
    ssrf: &mazbri_core::net::ssrf::SsrfChecker,
    webhook_client: &reqwest::Client,
) {
    let settings = settings_cache.get().await;
    let retention_days = billing_retention.get().await;
    let shanghai = chrono::FixedOffset::east_opt(8 * 3600).expect("+08:00 offset");
    let today_shanghai = chrono::Utc::now().with_timezone(&shanghai).date_naive();
    let day = if settings.schedule.use_previous_day {
        today_shanghai - chrono::Duration::days(1)
    } else {
        today_shanghai
    };
    let threshold =
        rust_decimal::Decimal::from_str(&format!("{:.8}", settings.loss_ratio_threshold))
            .unwrap_or_else(|_| rust_decimal::Decimal::new(5, 2));
    let options = mazbri_mgmt::services::billing::ReconciliationAuditOptions {
        loss_ratio_threshold: threshold,
        include_amount_recon: settings.sources.include_amount_recon,
        usage_records_retention_days: retention_days,
    };
    match mazbri_mgmt::services::billing::execute_reconciliation_audit(
        billing_db,
        analytics,
        day,
        &settings.default_scope_type,
        &settings.default_scope_id,
        options,
    )
    .await
    {
        Ok(result) => {
            if let Err(e) = settings_cache.mark_scheduled_run(chrono::Utc::now()).await {
                tracing::warn!("mark scheduled reconciliation run failed: {e}");
            }
            info!(
                date = %result.reconciliation_date,
                status = %result.status,
                discrepancy_id = %result.discrepancy_id,
                "scheduled reconciliation audit completed"
            );
            let mut alert_sent = None;
            if settings.alert.on_flagged
                && result.status == "flagged"
                && !settings.alert.webhook_url.trim().is_empty()
            {
                let body = serde_json::json!({
                    "event": "billing.reconciliation.flagged",
                    "discrepancy_id": result.discrepancy_id,
                    "reconciliation_date": result.reconciliation_date.to_string(),
                    "billable_call_count": result.billable_call_count,
                    "upstream_preagg_call_count": result.upstream_preagg_call_count,
                    "gateway_call_count": result.gateway_call_count,
                    "loss_ratio": result.loss_ratio.to_string(),
                    "status": result.status,
                });
                let sent = mazbri_mgmt::services::billing::send_reconciliation_alert_webhook(
                    ssrf,
                    webhook_client,
                    settings.alert.webhook_url.trim(),
                    &body,
                )
                .await;
                if let Err(e) = &sent {
                    tracing::warn!("reconciliation alert webhook failed: {e}");
                }
                alert_sent = Some(sent.is_ok());
            }
            log_reconciliation_run(
                audit,
                mazbri_mgmt::services::billing::scheduled_reconciliation_audit(
                    Ok(&result),
                    alert_sent,
                ),
            )
            .await;
        }
        Err(e) => {
            tracing::warn!("scheduled reconciliation audit failed: {e}");
            log_reconciliation_run(
                audit,
                mazbri_mgmt::services::billing::scheduled_reconciliation_audit(
                    Err(&e.to_string()),
                    None,
                ),
            )
            .await;
        }
    }
}

/// 定时对账的系统审计：遵循「启用审计日志」开关，失败（非成功）总是记录。
async fn log_reconciliation_run(audit: &audit::AuditService, request: audit::AuditLogRequest) {
    if request.status == audit::AuditStatus::Success && !audit.audit_enabled().await {
        return;
    }
    audit.log(request);
}

const RECONCILE_SUPERVISOR_LOCK_KEY: i64 = 0x6D7A_6272_7263_6E31;

struct ReconcileLeaderLock {
    conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    released: bool,
}

impl Drop for ReconcileLeaderLock {
    fn drop(&mut self) {
        if !self.released {
            self.conn.close_on_drop();
        }
    }
}

impl ReconcileLeaderLock {
    async fn try_acquire(pool: &sqlx::PgPool) -> Result<Option<Self>, sqlx::Error> {
        let mut conn = pool.acquire().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(RECONCILE_SUPERVISOR_LOCK_KEY)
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

    async fn is_alive(&mut self) -> bool {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&mut *self.conn)
            .await
            .is_ok()
    }
}

struct ReconciliationSupervisorDeps {
    admin_db: PgArc,
    billing_db: PgArc,
    analytics: Arc<mazbri_mgmt::analytics_client::AnalyticsHttpClient>,
    settings_cache: Arc<mazbri_mgmt::services::BillingReconciliationSettingsCache>,
    billing_retention: Arc<mazbri_mgmt::services::BillingRetentionCache>,
    audit: audit::AuditService,
    ssrf: mazbri_core::net::ssrf::SsrfChecker,
    webhook_client: reqwest::Client,
}

/// Always-on supervisor: enable/interval from admin DB (web UI), not fixed at process start.
fn spawn_reconciliation_supervisor(deps: ReconciliationSupervisorDeps) {
    let ReconciliationSupervisorDeps {
        admin_db,
        billing_db,
        analytics,
        settings_cache,
        billing_retention,
        audit,
        ssrf,
        webhook_client,
    } = deps;
    info!(
        "billing reconciliation settings supervisor started (reads runtime settings from admin DB, guarded by PG leader advisory lock)"
    );
    tokio::spawn(async move {
        use std::time::Instant;
        // Poll often so UI enable/disable applies without restart.
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        // Do not fire immediately on boot.
        ticker.tick().await;
        // Wait one full configured interval after process start / enable edge.
        let mut last_run_at = Instant::now();
        let mut leader_lock: Option<ReconcileLeaderLock> = None;
        loop {
            ticker.tick().await;
            let settings = settings_cache.get().await;
            if !settings.schedule.enabled {
                continue;
            }
            if let Some(ref mut lock) = leader_lock
                && !lock.is_alive().await
            {
                tracing::warn!(
                    "billing reconciliation leader lock connection dropped; re-acquiring"
                );
                leader_lock = None;
            }
            if leader_lock.is_none() {
                match ReconcileLeaderLock::try_acquire(admin_db.as_ref()).await {
                    Ok(Some(lock)) => {
                        info!("acquired billing reconciliation supervisor leader lock");
                        leader_lock = Some(lock);
                    }
                    Ok(None) => continue,
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to acquire billing reconciliation supervisor leader lock");
                        continue;
                    }
                }
            }
            let interval = Duration::from_secs(settings.schedule.interval_secs.max(60));
            if last_run_at.elapsed() < interval {
                continue;
            }
            run_scheduled_reconciliation(
                billing_db.as_ref(),
                analytics.as_ref(),
                &settings_cache,
                &billing_retention,
                &audit,
                &ssrf,
                &webhook_client,
            )
            .await;
            // Advance even on error to avoid tight error loops every 30s.
            last_run_at = Instant::now();
        }
    });
}

async fn serve_mgmt(app: Router, config: &MgmtApiConfig) -> Result<()> {
    let graceful_secs = config.server.graceful_shutdown_timeout_secs;
    let addr = config.server.socket_addr()?;
    let listen_backlog = config.server.listen_backlog();
    let listener = mazbri_core::net::bind_tcp_listener(addr, listen_backlog)?;
    info!(
        dev = mazbri_core::is_dev_flag(),
        listen_backlog, "mgmt 安全模式"
    );
    info!("Management API V2 server listening on {}", addr);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => { info!("Received Ctrl+C"); } () =
            mazbri_service::wait_for_termination_signal() => {
            info!("Received termination signal"); }
        }
        tokio::time::sleep(Duration::from_secs(graceful_secs)).await;
        info!("Graceful shutdown complete");
    })
    .await?;
    Ok(())
}

/// 注册指标并初始化审计的可信代理名单。
fn init_metrics_and_audit(config: &MgmtApiConfig) -> Result<()> {
    register_metrics()?;
    if let Err(e) = mazbri_mgmt::services::connector_metrics::register_connector_metrics() {
        tracing::warn!("connector metrics register skipped/failed: {e}");
    }
    if let Err(e) = audit::register_audit_metrics() {
        tracing::warn!("audit metrics register skipped/failed: {e}");
    }
    audit::init_trusted_proxies(&config.audit.trusted_proxies)
        .map_err(|e| anyhow::anyhow!("audit.trusted_proxies: {e}"))?;
    audit::actor_header::init_actor_signer(&config.audit)?;
    Ok(())
}

fn init_connector_runtime(config: &MgmtApiConfig) -> Arc<mazbri_upstream_runtime::RuntimeEngine> {
    // `[ssrf].allow_private_network`（默认 false）：与 bypass 同语义，开启时 WARN。
    config.ssrf.log_startup("mazbri-mgmt");
    Arc::new(
        mazbri_mgmt::services::upstream_connector::build_connector_runtime(
            config.ssrf.checker(),
            mazbri_upstream_runtime::RuntimeOptions::from(&config.connector_probe.runtime),
        ),
    )
}

/// 构造 bypass 管理探针 HTTP 客户端（共享 token；启动不拉 mTLS 证）。
fn init_bypass_probe_client(
    config: &MgmtApiConfig,
) -> Result<Arc<mazbri_mgmt::services::bypass_probe::BypassProbeClient>> {
    let client = mazbri_mgmt::services::bypass_probe::BypassProbeClient::new(
        config.bypass_probe_url.clone(),
        config.mgmt_probe_token.clone(),
    )?;
    info!(
        bypass_probe_url = %config.bypass_probe_url,
        "bypass mgmt probe HTTP client ready (token auth; no mTLS)"
    );
    Ok(Arc::new(client))
}

fn load_cert_service_cfg(config: &MgmtApiConfig) -> Result<Arc<handlers::CertServiceClientCfg>> {
    let cfg = Arc::new(handlers::CertServiceClientCfg {
        url: config.cert_service.base().to_owned(),
        token: get_cert_service_token()?,
    });
    info!("从环境变量加载 cert_service token");
    Ok(cfg)
}

struct BillingRuntime {
    reconciliation_settings: Arc<mazbri_mgmt::services::BillingReconciliationSettingsCache>,
    billing_retention: Arc<mazbri_mgmt::services::BillingRetentionCache>,
    ssrf_checker: Arc<mazbri_core::net::ssrf::SsrfChecker>,
    billing_service: Arc<mazbri_billing::BillingService>,
}

fn init_billing_runtime(
    config: &MgmtApiConfig,
    dbs: &MgmtDatabases,
    platform_db: &PgArc,
    analytics_client: &Arc<mazbri_mgmt::analytics_client::AnalyticsHttpClient>,
    cert_service: &Arc<handlers::CertServiceClientCfg>,
    cert_http_client: &reqwest::Client,
    audit: &audit::AuditService,
) -> Result<BillingRuntime> {
    let reconciliation_settings = Arc::new(
        mazbri_mgmt::services::BillingReconciliationSettingsCache::new(
            dbs.admin.clone(),
            config.billing_reconciliation.clone(),
        ),
    );
    let billing_retention = Arc::new(mazbri_mgmt::services::BillingRetentionCache::new(
        Arc::clone(cert_service),
        cert_http_client.clone(),
    ));
    let ssrf_checker = Arc::new(mazbri_core::net::ssrf::SsrfChecker::from(
        config.ssrf.checker(),
    ));
    let billing_service = Arc::new(mazbri_billing::BillingService::with_pgpool_and_retention(
        dbs.billing.clone(),
        mazbri_billing::BillingServiceConfig::default(),
        billing_retention.shared_days(),
    ));
    spawn_billing_background_jobs(BillingBackgroundJobsDeps {
        admin_db: &dbs.admin,
        billing_db: &dbs.billing,
        platform_db,
        analytics_client,
        reconcile_settings: &reconciliation_settings,
        billing_retention: &billing_retention,
        audit,
        recon_ssrf: (*ssrf_checker).clone(),
    })?;
    Ok(BillingRuntime {
        reconciliation_settings,
        billing_retention,
        ssrf_checker,
        billing_service,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-mgmt");
    let config_dir = Path::new(".");
    let config = load_mgmt_config()?;
    let service_name = config.service_name.as_str().to_owned();
    let log_routes = build_log_routes(&config.log_routes)?;
    let cert_service = load_cert_service_cfg(&config)?;
    let admin_handle = start_simple_admin_server(&service_name, &config.admin)?;
    let _log_guard = init_tracing_with_routes(&config.tracing, &service_name, &log_routes)?;
    info!("Mazbri Management API V2 starting...");
    info!("Configuration: {:?}", config.server);
    validate_security_config();
    init_metrics_and_audit(&config)?;
    let db = create_pool(&config.database, Some(config_dir)).await?;
    if let Some(ref handle) = admin_handle {
        handle.set_db_pool(Arc::clone(&db));
    }
    info!("Connected to database");
    let redis = connect_redis(&config).await?;
    let dbs = connect_mgmt_databases(&config, config_dir).await?;
    let product_service = build_product_service(&db);
    spawn_product_detail_watch(&db, &config, &product_service);
    let password_policy_cache = Arc::new(mazbri_mgmt::services::PasswordPolicyCache::new(
        dbs.admin.clone(),
    ));
    let auth_state =
        create_auth_state(&dbs.admin, &redis, Arc::clone(&password_policy_cache)).await?;
    if let Some(ref handle) = admin_handle {
        handle.set_ready(true);
        set_rpc_ready(&service_name, true);
        info!("Service marked as ready");
    }
    let (audit, audit_writer) = audit::AuditService::new(
        dbs.admin.clone(),
        &config.audit,
        Path::new(&config.tracing.log_dir),
    );
    let mfa_cache = Arc::new(mazbri_mgmt::mfa::MfaServiceCache::new(
        dbs.admin.clone(),
        config.mfa.clone(),
    ));
    let mfa_settings_cache = Arc::new(
        mazbri_mgmt::services::mfa_settings_cache::MfaSettingsCache::new(dbs.admin.clone()),
    );
    let analytics_client = create_analytics_client(&config)?;
    let cert_http_client = build_cert_http_client()?;
    let connector_run_limiter = Arc::new(
        mazbri_mgmt::services::connector_rate_limit::SlidingWindowLimiter::new(
            config.connector_probe.max_runs_per_minute,
            Duration::from_secs(60),
        ),
    );
    spawn_connector_run_cleanup(&db, &config.connector_probe);
    spawn_callback_secret_backfill(&db, &cert_http_client, &cert_service);
    let connector_runtime = init_connector_runtime(&config);
    let bypass_probe = init_bypass_probe_client(&config)?;
    let billing_runtime = init_billing_runtime(
        &config,
        &dbs,
        &db,
        &analytics_client,
        &cert_service,
        &cert_http_client,
        &audit,
    )?;
    let app_state = handlers::AppState {
        config: config.clone(),
        cert_service,
        redis: redis.clone(),
        db: db.clone(),
        auth_db: dbs.auth,
        ratelimit_db: dbs.ratelimit,
        cache_db: dbs.cache,
        billing_db: dbs.billing,
        billing_service: billing_runtime.billing_service,
        admin_db: dbs.admin,
        ssrf_checker: billing_runtime.ssrf_checker,
        product_service,
        audit: audit.clone(),
        auth_state: Arc::clone(&auth_state),
        analytics_client,
        cert_http_client,
        password_policy_cache,
        mfa_cache,
        mfa_settings_cache,
        billing_reconciliation_settings: billing_runtime.reconciliation_settings,
        billing_retention: billing_runtime.billing_retention,
        connector_run_limiter,
        connector_runtime,
        bypass_probe,
    };
    let app = create_router(app_state, &auth_state, audit);
    let served = serve_mgmt(app, &config).await;
    audit_writer
        .shutdown(Duration::from_secs(config.audit.shutdown_drain_secs))
        .await;
    served
}

struct BillingBackgroundJobsDeps<'a> {
    admin_db: &'a PgArc,
    billing_db: &'a PgArc,
    platform_db: &'a PgArc,
    analytics_client: &'a Arc<mazbri_mgmt::analytics_client::AnalyticsHttpClient>,
    reconcile_settings: &'a Arc<mazbri_mgmt::services::BillingReconciliationSettingsCache>,
    billing_retention: &'a Arc<mazbri_mgmt::services::BillingRetentionCache>,
    audit: &'a audit::AuditService,
    recon_ssrf: mazbri_core::net::ssrf::SsrfChecker,
}

fn spawn_billing_background_jobs(deps: BillingBackgroundJobsDeps<'_>) -> Result<()> {
    let recon_webhook_client = deps
        .recon_ssrf
        .build_safe_http_client(Duration::from_secs(5), Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("Failed to build reconciliation webhook safe client: {e}"))?;
    spawn_reconciliation_supervisor(ReconciliationSupervisorDeps {
        admin_db: Arc::clone(deps.admin_db),
        billing_db: Arc::clone(deps.billing_db),
        analytics: Arc::clone(deps.analytics_client),
        settings_cache: Arc::clone(deps.reconcile_settings),
        billing_retention: Arc::clone(deps.billing_retention),
        audit: deps.audit.clone(),
        ssrf: deps.recon_ssrf,
        webhook_client: recon_webhook_client,
    });
    mazbri_mgmt::services::billing::spawn_upstream_cost_settlement_sync(
        Arc::clone(deps.billing_db),
        Arc::clone(deps.platform_db),
        Arc::clone(deps.analytics_client),
        Arc::clone(deps.billing_retention),
    );
    Ok(())
}

fn build_mgmt_cors_layer() -> CorsLayer {
    // 带 --dev 时放行本地 Vite 端口；不带时 CORS 为空名单。
    if !mazbri_core::is_dev_flag() {
        return CorsLayer::new();
    }
    let dev_origins = [
        "http://localhost:5173",
        "http://127.0.0.1:5173",
        "http://localhost:3006",
        "http://127.0.0.1:3006",
    ];
    let mut origins = Vec::new();
    for origin in dev_origins {
        match origin.parse() {
            Ok(parsed) => origins.push(parsed),
            Err(e) => {
                tracing::error!(origin, error = %e, "invalid hardcoded dev CORS origin");
            }
        }
    }
    if origins.is_empty() {
        return CorsLayer::new();
    }
    info!(
        origins = ?dev_origins,
        "Mgmt CORS: development allow-list for local Vite only"
    );
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
            Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
            axum::http::header::ACCEPT,
            axum::http::HeaderName::from_static("x-request-id"),
            axum::http::HeaderName::from_static("x-mazbri-requested-with"),
            axum::http::HeaderName::from_static("x-requested-with"),
        ])
        .allow_credentials(true)
}

async fn security_headers_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(axum::http::header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| axum::http::HeaderValue::from_static("nosniff"));
    headers
        .entry(axum::http::header::X_FRAME_OPTIONS)
        .or_insert_with(|| axum::http::HeaderValue::from_static("DENY"));
    headers
        .entry(axum::http::header::REFERRER_POLICY)
        .or_insert_with(|| axum::http::HeaderValue::from_static("strict-origin-when-cross-origin"));
    headers
        .entry(axum::http::header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| {
            axum::http::HeaderValue::from_static(
                "frame-ancestors 'none'; object-src 'none'; base-uri 'self'",
            )
        });
    response
}

fn create_router(
    state: handlers::AppState,
    auth_state: &Arc<middleware::auth::AdminAuthState>,
    audit_service: audit::AuditService,
) -> Router {
    let base_middleware = ServiceBuilder::new()
        .layer(mazbri_service::http_trace_layer())
        .layer(axum::middleware::from_fn(
            mazbri_service::error_handler_middleware,
        ))
        .layer(axum::middleware::from_fn(
            mazbri_service::metrics_middleware,
        ))
        .layer(axum::middleware::from_fn(
            mazbri_service::request_id_middleware,
        ))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .layer(RequestBodyLimitLayer::new(10 * 1024 * 1024))
        .layer(build_mgmt_cors_layer())
        .layer(CompressionLayer::new());
    let protected_api_routes = Router::new()
        .nest("/certificates", proxy::cert::create_cert_proxy_routes())
        .merge(handlers::create_routes())
        // 授权在认证之内：先由 admin_auth_middleware 验证令牌并注入声明，
        // 再按集中式访问控制表做角色判定（未登记路由默认拒绝）。
        .layer(axum::middleware::from_fn(
            middleware::route_access::route_access_middleware,
        ))
        .layer(axum::middleware::from_fn(
            middleware::auth::admin_auth_middleware,
        ))
        .layer(axum::Extension(Arc::clone(auth_state)));
    let routes = Router::new()
        .nest("/api/v1/mgmt", protected_api_routes)
        .route("/health", get(health_check))
        .fallback(spa_fallback);
    // 审计层在 request_id 之内、鉴权之外：可拿到请求流水号，也能记录 401/403。
    audit::apply_audit_layers(routes, audit_service)
        .layer(base_middleware)
        .with_state(state)
}
async fn health_check() -> Html<&'static str> {
    Html(
        "<!DOCTYPE html><html><head><title>Mazbri Management API V2</title></head><body><h1>Mazbri Management API V2 - OK</h1><p><a href=\"/\">Go to Admin Panel</a></p></body></html>",
    )
}
fn validate_security_config() {
    let is_dev = mazbri_core::is_dev_flag();
    info!(
        "JWT secret will be loaded from database (system_settings table: jwt_master_key, jwt_salt)."
    );
    if let Ok(username) = std::env::var("MAZBRI_ADMIN_USERNAME") {
        info!("管理员用户名已配置: {}", username);
    } else if !is_dev {
        tracing::warn!(
            "MAZBRI_ADMIN_USERNAME not set. Using database credentials. \
             / MAZBRI_ADMIN_USERNAME 未设置。使用数据库凭据。"
        );
    }
    info!("安全配置已验证");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request as HttpRequest};
    use tower::ServiceExt;

    fn mock_lookup(path: &str) -> Option<Cow<'static, [u8]>> {
        match path {
            "index.html" => Some(Cow::Borrowed(b"<!doctype html><div id=root></div>")),
            "assets/app-1234abcd.js" => Some(Cow::Borrowed(b"console.log('ok');")),
            "assets/app-1234abcd.css" => Some(Cow::Borrowed(b"body{margin:0}")),
            "favicon.ico" => Some(Cow::Borrowed(b"\x00\x00\x01\x00")),
            "manifest.webmanifest" => Some(Cow::Borrowed(br#"{"name":"mazbri"}"#)),
            "sw.js" => Some(Cow::Borrowed(b"self.skipWaiting();")),
            "icon-192.png" => Some(Cow::Borrowed(b"\x89PNG")),
            _ => None,
        }
    }

    async fn body_bytes(resp: Response) -> Vec<u8> {
        to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("read body")
            .to_vec()
    }

    #[tokio::test]
    async fn root_and_index_serve_html_with_no_store_and_consistent_head() {
        for path in ["/", "/index.html"] {
            let get_resp = resolve_spa_fallback(&Method::GET, path, mock_lookup);
            assert_eq!(get_resp.status(), StatusCode::OK);
            assert_eq!(
                get_resp.headers().get(CONTENT_TYPE).unwrap(),
                "text/html; charset=utf-8"
            );
            assert_eq!(
                get_resp.headers().get(CACHE_CONTROL).unwrap(),
                NO_STORE_CACHE_CONTROL
            );
            let get_len = get_resp
                .headers()
                .get(CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            let get_body = body_bytes(get_resp).await;
            assert_eq!(get_body, b"<!doctype html><div id=root></div>");

            let head_resp = resolve_spa_fallback(&Method::HEAD, path, mock_lookup);
            assert_eq!(head_resp.status(), StatusCode::OK);
            assert_eq!(
                head_resp.headers().get(CONTENT_TYPE).unwrap(),
                "text/html; charset=utf-8"
            );
            assert_eq!(
                head_resp.headers().get(CACHE_CONTROL).unwrap(),
                NO_STORE_CACHE_CONTROL
            );
            assert_eq!(
                head_resp.headers().get(CONTENT_LENGTH).unwrap().to_str().unwrap(),
                get_len
            );
            assert_eq!(body_bytes(head_resp).await, b"");
        }
    }

    #[tokio::test]
    async fn cache_control_tiers_match_asset_types() {
        let hashed_js = resolve_spa_fallback(&Method::GET, "/assets/app-1234abcd.js", mock_lookup);
        assert_eq!(hashed_js.status(), StatusCode::OK);
        assert_eq!(
            hashed_js.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            hashed_js.headers().get(CACHE_CONTROL).unwrap(),
            IMMUTABLE_CACHE_CONTROL
        );

        let hashed_head =
            resolve_spa_fallback(&Method::HEAD, "/assets/app-1234abcd.css", mock_lookup);
        assert_eq!(hashed_head.status(), StatusCode::OK);
        assert_eq!(
            hashed_head.headers().get(CONTENT_TYPE).unwrap(),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            hashed_head.headers().get(CACHE_CONTROL).unwrap(),
            IMMUTABLE_CACHE_CONTROL
        );
        assert_eq!(body_bytes(hashed_head).await, b"");

        let sw = resolve_spa_fallback(&Method::GET, "/sw.js", mock_lookup);
        assert_eq!(sw.status(), StatusCode::OK);
        assert_eq!(
            sw.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(sw.headers().get(CACHE_CONTROL).unwrap(), NO_STORE_CACHE_CONTROL);

        let manifest = resolve_spa_fallback(&Method::GET, "/manifest.webmanifest", mock_lookup);
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(
            manifest.headers().get(CONTENT_TYPE).unwrap(),
            "application/manifest+json; charset=utf-8"
        );
        assert_eq!(
            manifest.headers().get(CACHE_CONTROL).unwrap(),
            NO_CACHE_CONTROL
        );

        for unhashed in ["/favicon.ico", "/icon-192.png"] {
            let resp = resolve_spa_fallback(&Method::GET, unhashed, mock_lookup);
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), NO_CACHE_CONTROL);
        }
    }

    #[tokio::test]
    async fn missing_static_assets_return_404_instead_of_index_html() {
        for missing in [
            "/assets/stale-chunk-9999.js",
            "/assets/does-not-exist",
            "/missing-sw.js",
            "/missing-icon.png",
            "/unknown.webmanifest",
            "/missing.html",
            "/../etc/passwd",
        ] {
            for method in [Method::GET, Method::HEAD] {
                let resp = resolve_spa_fallback(&method, missing, mock_lookup);
                assert_eq!(
                    resp.status(),
                    StatusCode::NOT_FOUND,
                    "{method} {missing} must return 404"
                );
                assert_eq!(
                    resp.headers().get(CACHE_CONTROL).unwrap(),
                    NO_STORE_CACHE_CONTROL
                );
                if method == Method::HEAD {
                    assert_eq!(body_bytes(resp).await, b"");
                }
            }
        }
    }

    #[tokio::test]
    async fn spa_routes_including_dotted_identifiers_fallback_to_index_html() {
        for route in [
            "/dashboard",
            "/operations/tenants",
            "/operations/tenants/acme.corp",
            "/operations/upstream-supply/suppliers/v1.2",
        ] {
            let resp = resolve_spa_fallback(&Method::GET, route, mock_lookup);
            assert_eq!(resp.status(), StatusCode::OK, "route {route}");
            assert_eq!(
                resp.headers().get(CONTENT_TYPE).unwrap(),
                "text/html; charset=utf-8"
            );
            assert_eq!(
                resp.headers().get(CACHE_CONTROL).unwrap(),
                NO_STORE_CACHE_CONTROL
            );
            assert_eq!(body_bytes(resp).await, b"<!doctype html><div id=root></div>");
        }
    }

    #[tokio::test]
    async fn api_fallback_returns_404_json_and_non_get_head_returns_405() {
        let api_get = resolve_spa_fallback(&Method::GET, "/api/unknown", mock_lookup);
        assert_eq!(api_get.status(), StatusCode::NOT_FOUND);
        assert_eq!(api_get.headers().get(CONTENT_TYPE).unwrap(), "application/json");
        assert_eq!(body_bytes(api_get).await, br#"{"error":"Not Found"}"#);

        let api_head = resolve_spa_fallback(&Method::HEAD, "/api/unknown.json", mock_lookup);
        assert_eq!(api_head.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_bytes(api_head).await, b"");

        let post_page = resolve_spa_fallback(&Method::POST, "/dashboard", mock_lookup);
        assert_eq!(post_page.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(post_page.headers().get(ALLOW).unwrap(), "GET, HEAD");
    }

    #[tokio::test]
    async fn head_requests_do_not_bypass_protected_api_routes() {
        async fn deny_unauth() -> StatusCode {
            StatusCode::UNAUTHORIZED
        }

        let app = Router::new()
            .nest(
                "/api/v1/mgmt",
                Router::new().fallback(deny_unauth),
            )
            .fallback(|method: Method, uri: Uri| async move {
                resolve_spa_fallback(&method, uri.path(), mock_lookup)
            })
            .layer(CompressionLayer::new());

        for api_path in [
            "/api/v1/mgmt/config-center/mazbri-gateway.toml",
            "/api/v1/mgmt/tenants/",
        ] {
            let req = HttpRequest::builder()
                .method(Method::HEAD)
                .uri(api_path)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "HEAD {api_path} must reach protected API router"
            );
        }

        let head_asset = HttpRequest::builder()
            .method(Method::HEAD)
            .uri("/assets/app-1234abcd.js")
            .header(axum::http::header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(head_asset).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CACHE_CONTROL).unwrap(),
            IMMUTABLE_CACHE_CONTROL
        );
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(body_bytes(resp).await, b"");
    }
}
