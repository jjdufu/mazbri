mod handlers;
mod router;
use crate::handlers::AppState;
use anyhow::Result;
use mazbri_admin::readiness::{CheckStatus, ReadinessResult};
use mazbri_admin::{AdminServerBuilder, AdminState};
use mazbri_analytics::clickhouse::ClickHouseClient;
use mazbri_analytics::greptimedb::GreptimeDBClient;
use mazbri_analytics::log_writer_metrics::register_log_writer_metrics;
use mazbri_analytics::{AnalyticsConfig, register_analytics_metrics};
use mazbri_core::ServiceName;
use mazbri_core::config::{ValidateConfig, build_log_routes, load_toml};
use mazbri_core::metrics::{HealthMetricsUpdater, register_health_metrics, set_rpc_ready};
use mazbri_core::{REGISTRY, init_tracing_with_routes};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};
fn start_admin_server(
    config: &AnalyticsConfig,
    service_name: &str,
) -> Result<Option<Arc<AdminState>>> {
    let admin_state = if config.admin.enabled {
        let server = AdminServerBuilder::new(service_name, config.admin.port)
            .bind_addr(&config.admin.bind_addr)
            .health_path(&config.admin.health_path)
            .ready_path(&config.admin.ready_path)
            .metrics_path(&config.admin.metrics_path)
            .registry(Arc::new(REGISTRY.clone()))
            .readiness_check_with_state(|st| async move {
                if st.is_ready() {
                    ReadinessResult::healthy(vec![])
                } else {
                    ReadinessResult {
                        status: CheckStatus::Failed,
                        checks: vec![],
                    }
                }
            })
            .build()?;
        let state = server.state();
        let _handle = server.spawn();
        info!("Admin server started on port {}", config.admin.port);
        if let Err(e) = register_health_metrics() {
            tracing::debug!(
                "Health metrics already registered or registration failed: {}",
                e
            );
        }
        let state_for_ready = Arc::clone(&state);
        let updater = HealthMetricsUpdater::new(service_name.to_owned(), None, None, None)
            .with_ready_check(move || state_for_ready.is_ready());
        drop(updater.spawn());
        set_rpc_ready(service_name, state.is_ready());
        info!("Health metrics updater started for {}", service_name);
        Some(state)
    } else {
        info!("Admin server disabled");
        None
    };
    Ok(admin_state)
}

async fn init_greptimedb(config: &AnalyticsConfig) -> Option<Arc<GreptimeDBClient>> {
    if let Some(ref greptimedb_config) = config.greptimedb {
        if greptimedb_config.http_url.is_empty() {
            info!("GreptimeDB 未配置");
            None
        } else {
            let targets = if config.metrics_targets.is_empty() {
                mazbri_analytics::greptimedb::default_service_targets()
            } else {
                config
                    .metrics_targets
                    .iter()
                    .map(|t| {
                        mazbri_analytics::greptimedb::ServiceMetricTarget::with_endpoints(
                            t.key.as_str().to_owned(),
                            t.name.clone(),
                            t.resolved_endpoints(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?
            };
            match GreptimeDBClient::new(greptimedb_config, targets) {
                Ok(client) => match client.test_connection().await {
                    Ok(()) => {
                        info!("GreptimeDB 连接已建立");
                        Some(Arc::new(client))
                    }
                    Err(e) => {
                        info!("GreptimeDB 连接失败，健康检查将报告不可用: {}", e);
                        Some(Arc::new(client))
                    }
                },
                Err(e) => {
                    info!("无法创建 GreptimeDB 客户端: {}", e);
                    None
                }
            }
        }
    } else {
        info!("GreptimeDB 未配置");
        None
    }
}

async fn init_clickhouse(config: &AnalyticsConfig) -> Result<Arc<ClickHouseClient>> {
    match ClickHouseClient::new(&config.clickhouse) {
        Ok(client) => match client.test_connection().await {
            Ok(()) => {
                info!("ClickHouse 连接已建立");
                Ok(Arc::new(client))
            }
            Err(e) => {
                info!("ClickHouse 连接失败，健康检查将报告不可用: {}", e);
                Ok(Arc::new(client))
            }
        },
        Err(e) => Err(anyhow::anyhow!("无法创建 ClickHouse 客户端: {e}")),
    }
}

fn spawn_background_tasks(
    config: &AnalyticsConfig,
    greptimedb_client: Option<&Arc<GreptimeDBClient>>,
    clickhouse_client: &Arc<ClickHouseClient>,
) -> Result<()> {
    // alerting / anomaly / slo / security 共用一条 mazbri_admin 连接池，避免各建一池
    // 把角色 CONNECTION LIMIT 打满后拖死 mgmt 登录。
    let admin_db_cfg = config
        .admin_database
        .as_ref()
        .or_else(|| config.alerting.as_ref().and_then(|a| a.database.as_ref()));
    let admin_pool = if let Some(db_cfg) = admin_db_cfg {
        Some(mazbri_core::create_lazy_pool(db_cfg, None)?)
    } else {
        None
    };
    if let (Some(alerting), Some(admin_pool)) = (config.alerting.as_ref(), admin_pool.as_ref()) {
        mazbri_analytics::alerting::spawn(
            alerting,
            &config.ssrf,
            greptimedb_client.cloned(),
            Arc::clone(clickhouse_client),
            Arc::clone(admin_pool),
        )?;
    }
    if let Some(ref security) = config.security {
        mazbri_analytics::security::spawn(
            security,
            Arc::clone(clickhouse_client),
            admin_pool.clone(),
        )?;
    } else {
        // 未配置时默认启用，便于本地链路验证
        let default_sec = mazbri_analytics::security::SecurityConfig {
            enabled: true,
            interval_secs: 60,
            key_spike_ratio: 10.0,
            ip_fail_threshold: 50,
        };
        mazbri_analytics::security::spawn(
            &default_sec,
            Arc::clone(clickhouse_client),
            admin_pool.clone(),
        )?;
    }

    if let Some(ref admin_pool) = admin_pool {
        let anom = config
            .anomaly
            .clone()
            .unwrap_or(mazbri_analytics::anomaly::AnomalyConfig {
                enabled: true,
                interval_secs: 300,
                yoy_ratio: 5.0,
                sigma: 3.0,
            });
        mazbri_analytics::anomaly::spawn(
            &anom,
            Arc::clone(clickhouse_client),
            Arc::clone(admin_pool),
        )?;
        let slo = config
            .slo
            .clone()
            .unwrap_or(mazbri_analytics::slo::SloConfig {
                enabled: true,
                interval_secs: 300,
            });
        mazbri_analytics::slo::spawn(&slo, greptimedb_client.cloned(), Arc::clone(admin_pool))?;
    }
    mazbri_analytics::pipeline_freshness::spawn(
        greptimedb_client.cloned(),
        Arc::clone(clickhouse_client),
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    mazbri_core::metrics::init_service_metrics("mazbri-analytics");
    let bootstrap_path = mazbri_core::config::resolve_bootstrap_path_mandatory()?;
    let config: AnalyticsConfig = load_toml(&bootstrap_path)?;
    config.validate()?;
    config.ssrf.log_startup("mazbri-analytics");
    if config.service_name.name() != ServiceName::Analytics {
        anyhow::bail!(
            "service_name 必须为 {}（当前 {}）",
            ServiceName::Analytics.as_str(),
            config.service_name.as_str()
        );
    }
    let service_name = config.service_name.as_str().to_owned();
    let log_routes = build_log_routes(&config.log_routes)?;
    let admin_state = start_admin_server(&config, &service_name)?;
    let _log_guard = init_tracing_with_routes(&config.tracing, &service_name, &log_routes)?;
    info!("Mazbri 分析服务启动中...");
    info!("使用内置配置（不依赖配置中心）");
    info!(host = % config.server.host, port = % config.server.port, "服务器配置");
    mazbri_core::register_metrics()
        .map_err(|e| anyhow::anyhow!("Failed to register core HTTP metrics: {e}"))?;
    register_analytics_metrics()
        .map_err(|e| anyhow::anyhow!("Failed to register analytics metrics: {e}"))?;
    register_log_writer_metrics()
        .map_err(|e| anyhow::anyhow!("Failed to register log writer metrics: {e}"))?;
    mazbri_analytics::pipeline_freshness::register_pipeline_freshness_metrics()
        .map_err(|e| anyhow::anyhow!("Failed to register pipeline freshness metrics: {e}"))?;
    info!("分析指标已注册");
    let greptimedb_client = init_greptimedb(&config).await;

    let clickhouse_client = init_clickhouse(&config).await?;

    if let Some(ref state) = admin_state {
        state.set_ready(true);
        set_rpc_ready(&service_name, true);
        info!("服务已就绪");
        tokio::spawn(run_admin_self_check(
            service_name.clone(),
            config.admin.clone(),
        ));
    }
    spawn_background_tasks(&config, greptimedb_client.as_ref(), &clickhouse_client)?;
    let internal_auth = if mazbri_core::is_dev_flag() && config.auth.internal_token.is_empty() {
        router::InternalAuthMode::DevBypass
    } else {
        router::InternalAuthMode::Required(Arc::from(config.auth.internal_token.as_str()))
    };
    let app_state = AppState {
        greptimedb_client,
        clickhouse_client,
        internal_auth,
    };
    let app = router::create_router(app_state);
    let addr = config.server.socket_addr()?;
    let listen_backlog = config.server.listen_backlog();
    let listener = mazbri_core::net::bind_tcp_listener(addr, listen_backlog)?;
    info!(listen_backlog, "分析服务监听于 {}", addr);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                () = mazbri_service::wait_for_termination_signal() => {},
            }
            info!("收到关闭信号，开始优雅关闭...");
        })
        .await?;
    info!("分析服务关闭完成");
    Ok(())
}

async fn run_admin_self_check(service_name: String, admin_config: mazbri_admin::AdminConfig) {
    tokio::time::sleep(Duration::from_secs(1)).await;

    let bind_host = if admin_config.bind_addr == "0.0.0.0" || admin_config.bind_addr == "::" {
        "127.0.0.1"
    } else {
        admin_config.bind_addr.as_str()
    };
    let base_url = format!("http://{}:{}", bind_host, admin_config.port);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            warn!(
                service = % service_name,
                error = % error,
                base_url = % base_url,
                "Analytics admin self-check client init failed"
            );
            return;
        }
    };

    check_admin_endpoint(
        &client,
        &service_name,
        &base_url,
        &admin_config.health_path,
        "health",
    )
    .await;
    check_admin_endpoint(
        &client,
        &service_name,
        &base_url,
        &admin_config.metrics_path,
        "metrics",
    )
    .await;
}

async fn check_admin_endpoint(
    client: &reqwest::Client,
    service_name: &str,
    base_url: &str,
    path: &str,
    label: &str,
) {
    let url = format!("{base_url}{path}");
    match client.get(&url).send().await {
        Ok(response) if response.status().is_success() => {
            info!(
                service = % service_name,
                endpoint = % label,
                url = % url,
                status = % response.status(),
                "Analytics admin endpoint reachable"
            );
        }
        Ok(response) => {
            warn!(
                service = % service_name,
                endpoint = % label,
                url = % url,
                status = % response.status(),
                "Analytics admin endpoint returned non-success status"
            );
        }
        Err(error) => {
            warn!(
                service = % service_name,
                endpoint = % label,
                url = % url,
                error = % error,
                "Analytics admin endpoint check failed"
            );
        }
    }
}
