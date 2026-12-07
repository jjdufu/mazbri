use super::{
    AppRuntimeSnapshot, METRICS_DATABASE, MetricCatalogItem, MetricDataPoint, MetricSeriesData,
    PrometheusEnvelope, PrometheusResult, REALTIME_LOOKBACK_SECS, ServiceHealthRow,
    ServiceMetricTarget, ServiceNodeInstance, endpoint_authority,
};
use crate::error::{AnalyticsError, Result};
use crate::greptimedb::client::{self, GreptimeDBClient};
use crate::greptimedb::components::{
    self, AppProbe, ComponentGroup, ComponentHealth, ComponentStatus, ProbeInstanceMap, app_status,
    assemble_components, middleware_probe_metric,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

impl GreptimeDBClient {
    pub(super) async fn load_component_snapshots_cached(
        &self,
    ) -> Result<std::sync::Arc<client::ComponentSnapshotTuple>> {
        self.caches
            .component_snapshots
            .try_get_with((), async {
                let tuple = Box::pin(async {
                    tokio::try_join!(
                        self.load_app_runtime_snapshots(),
                        self.load_probe_readings_with_instances(),
                        self.load_container_readings(),
                    )
                })
                .await?;
                Ok::<_, AnalyticsError>(std::sync::Arc::new(tuple))
            })
            .await
            .map_err(|e| {
                if e.to_string().contains("超时") || e.to_string().contains("timed out") {
                    AnalyticsError::QueryTimeout(e.to_string())
                } else {
                    AnalyticsError::GreptimeDB(e.to_string())
                }
            })
    }

    /// 组件健康列表（应用服务 + 中间件 + 观测组件），异常在前。
    pub(super) async fn load_components(&self) -> Result<Vec<ComponentHealth>> {
        let snap = self.load_component_snapshots_cached().await?;
        let (rows, (probes, _), containers) = &*snap;
        let apps = rows
            .iter()
            .map(|(k, r)| {
                (
                    k.clone(),
                    AppProbe {
                        health_ok: r.health_ok,
                        ready: r.ready,
                        config_center: r.config_center,
                        under_replicated: r.under_replicated,
                    },
                )
            })
            .collect();
        let versions = rows
            .iter()
            .filter_map(|(k, r)| r.version.clone().map(|v| (k.clone(), v)))
            .collect();
        Ok(assemble_components(
            &self.service_targets,
            &apps,
            &versions,
            probes,
            containers,
        ))
    }

    /// Service health matrix rows for page 1.1.
    ///
    /// # Errors
    ///
    /// Propagates Prometheus query or `GreptimeDB` failures.
    pub async fn query_services_health(&self) -> Result<Vec<ServiceHealthRow>> {
        let cached = self
            .caches
            .services_health
            .try_get_with((), async {
                let rows = self
                    .with_query_timeout("metrics_services_health", async {
                        self.load_service_health_rows().await
                    })
                    .await?;
                Ok::<_, AnalyticsError>(std::sync::Arc::new(rows))
            })
            .await
            .map_err(|e| {
                if e.to_string().contains("超时") || e.to_string().contains("timed out") {
                    AnalyticsError::QueryTimeout(e.to_string())
                } else {
                    AnalyticsError::GreptimeDB(e.to_string())
                }
            })?;
        Ok((*cached).clone())
    }

    async fn load_service_health_rows(&self) -> Result<Vec<ServiceHealthRow>> {
        let snap = self.load_component_snapshots_cached().await?;
        let mut rows = snap.0.clone();
        let (probes, probe_instances) = &snap.1;
        let containers = &snap.2;
        let apps = rows
            .iter()
            .map(|(k, r)| {
                (
                    k.clone(),
                    AppProbe {
                        health_ok: r.health_ok,
                        ready: r.ready,
                        config_center: r.config_center,
                        under_replicated: r.under_replicated,
                    },
                )
            })
            .collect();
        let versions = rows
            .iter()
            .filter_map(|(k, r)| r.version.clone().map(|v| (k.clone(), v)))
            .collect();
        let components =
            assemble_components(&self.service_targets, &apps, &versions, probes, containers);

        let mut middleware_insts =
            build_middleware_instances(&components, probe_instances, containers, &self.http_url);

        // 并发解析全部节点实例的 IP 地址（DNS 超时 200ms 兜底，绝不阻塞健康接口）
        populate_resolved_node_ips(&mut rows, &mut middleware_insts).await;

        Ok(components
            .into_iter()
            .map(|c| {
                let start_ts = containers.running.get(&c.key).and_then(|v| epoch_secs(*v));
                let app = rows.remove(&c.key);
                let mw_insts = middleware_insts.remove(&c.key);
                component_to_health_row(c, start_ts, app, mw_insts)
            })
            .collect())
    }

    async fn load_app_runtime_snapshots(&self) -> Result<BTreeMap<String, AppRuntimeSnapshot>> {
        let window = REALTIME_LOOKBACK_SECS;
        let health = self.query_instant_vector(r#"mazbri_rpc_health_check{status="healthy"}"#);
        let ready = self.query_instant_vector("max by (service, instance) (mazbri_rpc_ready)");
        let config = self
            .query_instant_vector("max by (service, instance) (mazbri_config_center_connected)");
        let active = self
            .query_instant_vector("max by (service, instance) (mazbri_db_pool_active_connections)");
        let idle = self
            .query_instant_vector("max by (service, instance) (mazbri_db_pool_idle_connections)");
        let panics =
            self.query_instant_vector("sum by (service, instance) (mazbri_recovered_panics_total)");
        let busy_query = format!(
            "sum by (service, instance) (rate(tokio_worker_busy_seconds_total[{window}s])) / (sum by (service, instance) (tokio_workers) > 0)"
        );
        let busy = self.query_instant_vector(&busy_query);
        let started =
            self.query_instant_vector("max by (service, instance) (process_start_time_seconds)");
        let cpu_query =
            format!("sum by (service, instance) (rate(process_cpu_seconds_total[{window}s]))");
        let cpu = self.query_instant_vector(&cpu_query);
        let memory =
            self.query_instant_vector("sum by (service, instance) (process_resident_memory_bytes)");
        let fds = self.query_instant_vector("sum by (service, instance) (process_open_fds)");
        let build = self.query_instant_vector(
            "max by (service, instance, version, git_sha) (mazbri_build_info)",
        );
        let (health, ready, config, active, idle, panics, busy, started, cpu, memory, fds, build) =
            Box::pin(async {
                tokio::try_join!(
                    health, ready, config, active, idle, panics, busy, started, cpu, memory, fds,
                    build
                )
            })
            .await?;

        Ok(assemble_app_runtime_snapshots(
            &self.service_targets,
            &AppVectorInputs {
                health,
                ready,
                config,
                active,
                idle,
                panics,
                busy,
                started,
                cpu,
                memory,
                fds,
                build,
            },
        ))
    }

    /// `eval_at` 为 Unix 秒时带 Prometheus `time=`，使跟窗 KPI 在窗终点求值。
    pub(super) async fn prometheus_instant_value_opt_at(
        &self,
        query: &str,
        eval_at: Option<i64>,
    ) -> Result<Option<f64>> {
        let mut url = format!(
            "{}/v1/prometheus/api/v1/query?db={}&query={}",
            self.http_url,
            METRICS_DATABASE,
            urlencoding::encode(query)
        );
        if let Some(ts) = eval_at {
            let _ = write!(url, "&time={ts}");
        }
        let envelope = self
            .client
            .get(url)
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await?
            .error_for_status()?
            .json::<PrometheusEnvelope>()
            .await?;
        ensure_prometheus_success(&envelope)?;
        Ok(envelope
            .data
            .as_ref()
            .and_then(|data| data.result.first())
            .and_then(|result| result.value.as_ref())
            .and_then(|(_, value)| parse_prometheus_number(value)))
    }

    pub(super) async fn prometheus_instant_value_at(
        &self,
        query: &str,
        eval_at: Option<i64>,
    ) -> Result<f64> {
        Ok(self
            .prometheus_instant_value_opt_at(query, eval_at)
            .await?
            .unwrap_or(0.0))
    }
    /// 按某标签拆分的即时向量（标签值 → 数值）。
    /// 执行 `PromQL` 即时查询，返回每条序列的标签与数值（非有限值的序列被丢弃）。
    ///
    /// # Errors
    ///
    /// 网络失败、HTTP 非 2xx、响应无法解析或 Prometheus 返回错误状态时返回错误。
    pub async fn query_instant_vector(
        &self,
        query: &str,
    ) -> Result<Vec<(BTreeMap<String, String>, f64)>> {
        self.query_instant_vector_at(query, None).await
    }

    /// 执行带可选求值时间 `eval_at`（Unix 秒）的 `PromQL` 即时向量查询。
    ///
    /// # Errors
    ///
    /// 网络失败、HTTP 非 2xx、响应无法解析或 Prometheus 返回错误状态时返回错误。
    pub async fn query_instant_vector_at(
        &self,
        query: &str,
        eval_at: Option<i64>,
    ) -> Result<Vec<(BTreeMap<String, String>, f64)>> {
        self.with_query_timeout("prometheus_instant_vector", async {
            let mut url = format!(
                "{}/v1/prometheus/api/v1/query?db={}&query={}",
                self.http_url,
                METRICS_DATABASE,
                urlencoding::encode(query)
            );
            if let Some(ts) = eval_at {
                let _ = write!(url, "&time={ts}");
            }
            let envelope = self
                .client
                .get(url)
                .basic_auth(&self.user, Some(&self.password))
                .send()
                .await?
                .error_for_status()?
                .json::<PrometheusEnvelope>()
                .await?;
            ensure_prometheus_success(&envelope)?;
            Ok(envelope.data.map_or_default(|data| {
                data.result
                    .into_iter()
                    .filter_map(|r| {
                        let value = r
                            .value
                            .as_ref()
                            .and_then(|(_, v)| parse_prometheus_number(v))?;
                        Some((r.metric, value))
                    })
                    .collect()
            }))
        })
        .await
    }
    pub(super) async fn prometheus_range_values(
        &self,
        query: &str,
        start_time: i64,
        end_time: i64,
        step: u64,
    ) -> Result<Vec<MetricSeriesData>> {
        let url = format!(
            "{}/v1/prometheus/api/v1/query_range?db={}&query={}&start={}&end={}&step={}",
            self.http_url,
            METRICS_DATABASE,
            urlencoding::encode(query),
            start_time,
            end_time,
            step
        );
        let envelope = self
            .client
            .get(url)
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await?
            .error_for_status()?
            .json::<PrometheusEnvelope>()
            .await?;
        ensure_prometheus_success(&envelope)?;
        Ok(envelope
            .data
            .map_or_default(|data| data.result.into_iter().map(range_series).collect()))
    }
}

pub(super) fn range_series(result: PrometheusResult) -> MetricSeriesData {
    let points = result
        .values
        .unwrap_or_default()
        .iter()
        .filter_map(|(timestamp, value)| {
            Some(MetricDataPoint {
                timestamp: parse_prometheus_timestamp(timestamp)?,
                value: parse_prometheus_number(value)?,
            })
        })
        .collect();
    MetricSeriesData {
        labels: result.metric,
        points,
    }
}
fn ensure_prometheus_success(envelope: &PrometheusEnvelope) -> Result<()> {
    if envelope.status == "success" {
        return Ok(());
    }
    Err(AnalyticsError::GreptimeDB(format!(
        "Prometheus query failed: {}",
        envelope.error.as_deref().unwrap_or("unknown error")
    )))
}
fn parse_prometheus_timestamp(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(mazbri_core::num::f64_to_i64))
        .or_else(|| {
            value
                .as_str()?
                .parse::<f64>()
                .ok()
                .map(mazbri_core::num::f64_to_i64)
        })
}
fn parse_prometheus_number(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// 服务 → `版本 (git_sha)`；同一服务多条序列（滚动发布期间）取版本号最大的一条。
type VectorRows = Vec<(BTreeMap<String, String>, f64)>;
type ServiceInstMap<T> = BTreeMap<(String, String), T>;

pub(super) struct AppVectorInputs {
    pub(super) health: VectorRows,
    pub(super) ready: VectorRows,
    pub(super) config: VectorRows,
    pub(super) active: VectorRows,
    pub(super) idle: VectorRows,
    pub(super) panics: VectorRows,
    pub(super) busy: VectorRows,
    pub(super) started: VectorRows,
    pub(super) cpu: VectorRows,
    pub(super) memory: VectorRows,
    pub(super) fds: VectorRows,
    pub(super) build: VectorRows,
}

fn index_by_service_instance(rows: &[(BTreeMap<String, String>, f64)]) -> ServiceInstMap<f64> {
    let mut out = BTreeMap::new();
    for (labels, value) in rows {
        let Some(service) = labels.get("service").filter(|s| !s.is_empty()) else {
            continue;
        };
        let inst = labels
            .get("instance")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| service.clone());
        out.insert((service.clone(), inst), *value);
    }
    out
}

fn parse_literal_ip_from_authority(authority: &str) -> Option<String> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
        return Some(sock.ip().to_string());
    }
    let host = trimmed
        .strip_prefix('[')
        .and_then(|s| s.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| trimmed.rsplit_once(':').map_or(trimmed, |(h, _)| h));
    host.parse::<std::net::IpAddr>()
        .ok()
        .map(|ip| ip.to_string())
}

fn component_to_health_row(
    c: ComponentHealth,
    container_start_ts: Option<i64>,
    app: Option<AppRuntimeSnapshot>,
    mw_insts: Option<Vec<ServiceNodeInstance>>,
) -> ServiceHealthRow {
    if let Some(app) = app {
        return ServiceHealthRow {
            service: c.key,
            name: c.name,
            group: c.group,
            status: c.status,
            reasons: c.reasons,
            health_ok: app.health_ok,
            ready: app.ready,
            config_center: app.config_center,
            container_running: c.container_running,
            restarts_1h: c.restarts_1h,
            db_pool_usage: app.db_pool_usage,
            panic_count: app.panic_count,
            tokio_busy: app.tokio_busy,
            last_restart_ts: app.last_restart_ts.or(container_start_ts),
            version: c.version.or(app.version),
            cpu_cores: app.cpu_cores.or(c.cpu_cores),
            memory_bytes: app.memory_bytes.or(c.memory_bytes),
            open_fds: app.open_fds,
            total_instances: app.total_instances,
            healthy_instances: app.healthy_instances,
            instances: app.instances,
        };
    }
    let health_ok = matches!(c.status, ComponentStatus::Green | ComponentStatus::Yellow);
    let ready = match c.status {
        ComponentStatus::Green => Some(true),
        ComponentStatus::Yellow | ComponentStatus::Red => Some(false),
        ComponentStatus::Unknown => None,
    };
    let instances = mw_insts.unwrap_or_default();
    let total_instances = instances
        .len()
        .max(usize::from(c.container_running == Some(true) || health_ok));
    let healthy_instances = if instances.is_empty() {
        usize::from(health_ok)
    } else {
        instances.iter().filter(|i| i.health_ok).count()
    };
    ServiceHealthRow {
        service: c.key,
        name: c.name,
        group: c.group,
        status: c.status,
        reasons: c.reasons,
        health_ok,
        ready,
        config_center: None,
        container_running: c.container_running,
        restarts_1h: c.restarts_1h,
        db_pool_usage: None,
        panic_count: None,
        tokio_busy: None,
        last_restart_ts: container_start_ts,
        version: c.version,
        cpu_cores: c.cpu_cores,
        memory_bytes: c.memory_bytes,
        open_fds: None,
        total_instances,
        healthy_instances,
        instances,
    }
}

async fn populate_resolved_node_ips(
    rows: &mut BTreeMap<String, AppRuntimeSnapshot>,
    middleware_insts: &mut BTreeMap<String, Vec<ServiceNodeInstance>>,
) {
    let mut authorities: Vec<String> = Vec::new();
    for inst in rows.values().flat_map(|s| &s.instances) {
        if inst.node_ip.is_none() && !authorities.iter().any(|a| a == &inst.instance) {
            authorities.push(inst.instance.clone());
        }
    }
    for inst in middleware_insts.values().flatten() {
        if inst.node_ip.is_none() && !authorities.iter().any(|a| a == &inst.instance) {
            authorities.push(inst.instance.clone());
        }
    }
    let resolved_ips = resolve_instance_ips(&authorities).await;
    for inst in rows.values_mut().flat_map(|s| &mut s.instances) {
        if inst.node_ip.is_none()
            && let Some(ip) = resolved_ips.get(&inst.instance)
        {
            inst.node_ip = Some(ip.clone());
        }
    }
    for inst in middleware_insts.values_mut().flatten() {
        if inst.node_ip.is_none()
            && let Some(ip) = resolved_ips.get(&inst.instance)
        {
            inst.node_ip = Some(ip.clone());
        }
    }
}

async fn resolve_instance_ips(authorities: &[String]) -> BTreeMap<String, String> {
    use tokio::task::JoinSet;
    use tokio::time::{Duration, timeout};
    let mut set = JoinSet::new();
    for auth in authorities {
        let auth = auth.clone();
        set.spawn(async move {
            if let Some(ip) = parse_literal_ip_from_authority(&auth) {
                return Some((auth, ip));
            }
            let lookup_target = if auth.contains(':') {
                auth.clone()
            } else {
                format!("{auth}:80")
            };
            let resolved = timeout(
                Duration::from_millis(200),
                tokio::net::lookup_host(lookup_target),
            )
            .await
            .ok()?
            .ok()?
            .next()?
            .ip()
            .to_string();
            Some((auth, resolved))
        });
    }
    let mut out = BTreeMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some((auth, ip))) = res {
            out.insert(auth, ip);
        }
    }
    out
}

fn build_instance_versions(build: &[(BTreeMap<String, String>, f64)]) -> ServiceInstMap<String> {
    let mut best: BTreeMap<(String, String), (Vec<u64>, String)> = BTreeMap::new();
    for (labels, _) in build {
        let (Some(service), Some(version)) = (labels.get("service"), labels.get("version")) else {
            continue;
        };
        let inst = labels
            .get("instance")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| service.clone());
        let text = match labels.get("git_sha") {
            Some(sha) if !sha.is_empty() => format!("{version} ({sha})"),
            _ => version.clone(),
        };
        let key = version_key(version);
        let map_key = (service.clone(), inst);
        match best.get(&map_key) {
            Some((current, _)) if *current >= key => {}
            _ => {
                best.insert(map_key, (key, text));
            }
        }
    }
    best.into_iter().map(|(k, (_, text))| (k, text)).collect()
}

struct IndexedAppVectors {
    health: ServiceInstMap<(f64, Option<String>)>,
    ready: ServiceInstMap<f64>,
    config: ServiceInstMap<f64>,
    active: ServiceInstMap<f64>,
    idle: ServiceInstMap<f64>,
    panics: ServiceInstMap<f64>,
    busy: ServiceInstMap<f64>,
    started: ServiceInstMap<f64>,
    cpu: ServiceInstMap<f64>,
    memory: ServiceInstMap<f64>,
    fds: ServiceInstMap<f64>,
    inst_versions: ServiceInstMap<String>,
    svc_versions: BTreeMap<String, String>,
}

impl IndexedAppVectors {
    fn from_inputs(inputs: &AppVectorInputs) -> Self {
        let mut health = BTreeMap::new();
        for (labels, value) in &inputs.health {
            let Some(service) = labels.get("service").filter(|s| !s.is_empty()) else {
                continue;
            };
            let inst = labels
                .get("instance")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| service.clone());
            let endpoint = labels.get("endpoint").filter(|s| !s.is_empty()).cloned();
            health.insert((service.clone(), inst), (*value, endpoint));
        }
        Self {
            health,
            ready: index_by_service_instance(&inputs.ready),
            config: index_by_service_instance(&inputs.config),
            active: index_by_service_instance(&inputs.active),
            idle: index_by_service_instance(&inputs.idle),
            panics: index_by_service_instance(&inputs.panics),
            busy: index_by_service_instance(&inputs.busy),
            started: index_by_service_instance(&inputs.started),
            cpu: index_by_service_instance(&inputs.cpu),
            memory: index_by_service_instance(&inputs.memory),
            fds: index_by_service_instance(&inputs.fds),
            inst_versions: build_instance_versions(&inputs.build),
            svc_versions: build_versions(inputs.build.clone()),
        }
    }

    fn collect_target_instances(
        &self,
        target: &ServiceMetricTarget,
    ) -> BTreeMap<String, Option<String>> {
        let mut out: BTreeMap<String, Option<String>> = BTreeMap::new();
        for ep in &target.endpoints {
            if let Some(auth) = endpoint_authority(ep) {
                out.entry(auth).or_insert_with(|| Some(ep.clone()));
            }
        }
        for ((svc, inst), (_, ep)) in &self.health {
            if svc == &target.key {
                let entry = out.entry(inst.clone()).or_insert(None);
                if entry.is_none() {
                    entry.clone_from(ep);
                }
            }
        }
        for map in [
            &self.ready,
            &self.config,
            &self.cpu,
            &self.memory,
            &self.fds,
            &self.started,
        ] {
            for (svc, inst) in map.keys() {
                if svc == &target.key {
                    out.entry(inst.clone()).or_insert(None);
                }
            }
        }
        for (svc, inst) in self.inst_versions.keys() {
            if svc == &target.key {
                out.entry(inst.clone()).or_insert(None);
            }
        }
        out
    }

    fn build_node_instance(
        &self,
        service_key: &str,
        inst: String,
        endpoint: Option<String>,
    ) -> (ServiceNodeInstance, f64, f64) {
        let key = (service_key.to_owned(), inst.clone());
        let inst_health_ok = self.health.get(&key).is_some_and(|(v, _)| *v >= 1.0);
        let inst_ready = self.ready.get(&key).map(|v| *v >= 1.0);
        let inst_config = self.config.get(&key).map(|v| *v >= 1.0);
        let active = self.active.get(&key).copied().unwrap_or(0.0);
        let idle = self.idle.get(&key).copied().unwrap_or(0.0);
        let denom = active + idle;
        let db_pool_usage = (denom > 0.0).then(|| active / denom);
        let (status, _) = app_status(AppProbe {
            health_ok: inst_health_ok,
            ready: inst_ready,
            config_center: inst_config,
            under_replicated: false,
        });
        let node = ServiceNodeInstance {
            node_ip: parse_literal_ip_from_authority(&inst),
            instance: inst,
            endpoint,
            status,
            health_ok: inst_health_ok,
            ready: inst_ready,
            config_center: inst_config,
            version: self
                .inst_versions
                .get(&key)
                .cloned()
                .or_else(|| self.svc_versions.get(service_key).cloned()),
            cpu_cores: self.cpu.get(&key).copied(),
            memory_bytes: self.memory.get(&key).copied(),
            open_fds: self.fds.get(&key).copied(),
            tokio_busy: self.busy.get(&key).copied(),
            db_pool_usage,
            panic_count: self.panics.get(&key).copied(),
            last_restart_ts: self.started.get(&key).and_then(|v| epoch_secs(*v)),
        };
        (node, active, idle)
    }
}

fn sum_opt_metric(
    instances: &[ServiceNodeInstance],
    f: impl Fn(&ServiceNodeInstance) -> Option<f64>,
) -> Option<f64> {
    let mut acc: Option<f64> = None;
    for item in instances {
        if let Some(v) = f(item) {
            acc = Some(acc.unwrap_or(0.0) + v);
        }
    }
    acc
}

pub(super) fn assemble_app_runtime_snapshots(
    targets: &[ServiceMetricTarget],
    inputs: &AppVectorInputs,
) -> BTreeMap<String, AppRuntimeSnapshot> {
    let indexed = IndexedAppVectors::from_inputs(inputs);
    targets
        .iter()
        .map(|target| {
            let instance_endpoints = indexed.collect_target_instances(target);
            let mut instances = Vec::with_capacity(instance_endpoints.len());
            let mut total_active = 0.0;
            let mut total_idle = 0.0;
            for (inst, ep) in instance_endpoints {
                let (node, a, i) = indexed.build_node_instance(&target.key, inst, ep);
                total_active += a;
                total_idle += i;
                instances.push(node);
            }
            let total_instances = instances.len();
            let healthy_instances = instances
                .iter()
                .filter(|i| i.health_ok && i.ready != Some(false))
                .count();
            let any_health_ok = instances.iter().any(|i| i.health_ok);
            let under_replicated =
                total_instances > 1 && any_health_ok && healthy_instances < total_instances;
            let ready = if instances.iter().all(|i| i.ready.is_none()) {
                None
            } else if any_health_ok && healthy_instances > 0 {
                Some(!instances.iter().all(|i| i.ready == Some(false)))
            } else {
                Some(false)
            };
            let config_center = if instances.iter().all(|i| i.config_center.is_none()) {
                None
            } else {
                Some(!instances.iter().any(|i| i.config_center == Some(false)))
            };
            let denom = total_active + total_idle;
            let busy_vals: Vec<f64> = instances.iter().filter_map(|i| i.tokio_busy).collect();
            let tokio_busy = (!busy_vals.is_empty()).then(|| {
                let count_f64 = f64::from(u32::try_from(busy_vals.len()).unwrap_or(u32::MAX));
                busy_vals.iter().sum::<f64>() / count_f64
            });
            let last_restart_ts = instances.iter().filter_map(|i| i.last_restart_ts).max();
            (
                target.key.clone(),
                AppRuntimeSnapshot {
                    health_ok: any_health_ok,
                    ready,
                    config_center,
                    under_replicated,
                    db_pool_usage: (denom > 0.0).then(|| total_active / denom),
                    panic_count: sum_opt_metric(&instances, |i| i.panic_count),
                    tokio_busy,
                    last_restart_ts,
                    version: indexed.svc_versions.get(&target.key).cloned(),
                    cpu_cores: sum_opt_metric(&instances, |i| i.cpu_cores),
                    memory_bytes: sum_opt_metric(&instances, |i| i.memory_bytes),
                    open_fds: sum_opt_metric(&instances, |i| i.open_fds),
                    total_instances,
                    healthy_instances,
                    instances,
                },
            )
        })
        .collect()
}

fn build_middleware_instances(
    components: &[ComponentHealth],
    probe_instances: &ProbeInstanceMap,
    containers: &components::ContainerReadings,
    greptime_http_url: &str,
) -> BTreeMap<String, Vec<ServiceNodeInstance>> {
    let mut out: BTreeMap<String, Vec<ServiceNodeInstance>> = BTreeMap::new();
    for comp in components {
        if comp.group == ComponentGroup::App {
            continue;
        }
        let mut list: Vec<ServiceNodeInstance> = Vec::new();
        if let Some(metric) = middleware_probe_metric(&comp.key)
            && let Some(tuples) = probe_instances.get(metric)
        {
            for (inst, ep, val) in tuples {
                let is_up_metric = matches!(metric, "pg_up" | "redis_up");
                let inst_ok = if is_up_metric { *val >= 1.0 } else { true };
                let inst_status = if inst_ok {
                    comp.status
                } else {
                    ComponentStatus::Red
                };
                list.push(ServiceNodeInstance {
                    node_ip: parse_literal_ip_from_authority(inst),
                    instance: inst.clone(),
                    endpoint: ep.clone(),
                    status: inst_status,
                    health_ok: inst_ok,
                    ready: Some(inst_ok),
                    config_center: None,
                    version: None,
                    cpu_cores: comp.cpu_cores,
                    memory_bytes: comp.memory_bytes,
                    open_fds: None,
                    tokio_busy: None,
                    db_pool_usage: None,
                    panic_count: None,
                    last_restart_ts: containers
                        .running
                        .get(&comp.key)
                        .and_then(|v| epoch_secs(*v)),
                });
            }
        } else if comp.key == "greptimedb"
            && let Some(auth) = endpoint_authority(greptime_http_url)
        {
            let inst_ok = matches!(
                comp.status,
                ComponentStatus::Green | ComponentStatus::Yellow
            );
            list.push(ServiceNodeInstance {
                node_ip: parse_literal_ip_from_authority(&auth),
                instance: auth,
                endpoint: Some(greptime_http_url.to_owned()),
                status: comp.status,
                health_ok: inst_ok,
                ready: Some(inst_ok),
                config_center: None,
                version: None,
                cpu_cores: comp.cpu_cores,
                memory_bytes: comp.memory_bytes,
                open_fds: None,
                tokio_busy: None,
                db_pool_usage: None,
                panic_count: None,
                last_restart_ts: containers
                    .running
                    .get(&comp.key)
                    .and_then(|v| epoch_secs(*v)),
            });
        } else if let Some(names) = containers.instances.get(&comp.key) {
            let count_f64 = f64::from(u32::try_from(names.len().max(1)).unwrap_or(1));
            for name in names {
                let clean = name.trim_start_matches('/').to_owned();
                let inst_ok = matches!(
                    comp.status,
                    ComponentStatus::Green | ComponentStatus::Yellow
                );
                list.push(ServiceNodeInstance {
                    node_ip: parse_literal_ip_from_authority(&clean),
                    instance: clean,
                    endpoint: None,
                    status: comp.status,
                    health_ok: inst_ok,
                    ready: Some(inst_ok),
                    config_center: None,
                    version: None,
                    cpu_cores: comp.cpu_cores.map(|v| v / count_f64),
                    memory_bytes: comp.memory_bytes.map(|v| v / count_f64),
                    open_fds: None,
                    tokio_busy: None,
                    db_pool_usage: None,
                    panic_count: None,
                    last_restart_ts: containers
                        .running
                        .get(&comp.key)
                        .and_then(|v| epoch_secs(*v)),
                });
            }
        }
        if !list.is_empty() {
            out.insert(comp.key.clone(), list);
        }
    }
    out
}

pub(super) fn build_versions(
    build: Vec<(BTreeMap<String, String>, f64)>,
) -> BTreeMap<String, String> {
    let mut best: BTreeMap<String, (Vec<u64>, String)> = BTreeMap::new();
    for (labels, _) in build {
        let (Some(service), Some(version)) = (labels.get("service"), labels.get("version")) else {
            continue;
        };
        let text = match labels.get("git_sha") {
            Some(sha) if !sha.is_empty() => format!("{version} ({sha})"),
            _ => version.clone(),
        };
        let key = version_key(version);
        match best.get(service) {
            Some((current, _)) if *current >= key => {}
            _ => {
                best.insert(service.clone(), (key, text));
            }
        }
    }
    best.into_iter()
        .map(|(svc, (_, text))| (svc, text))
        .collect()
}

/// `0.2.10` → `[0, 2, 10]`；非数字段记为 0。
fn version_key(version: &str) -> Vec<u64> {
    version
        .split(['.', '-', '+'])
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// 有限且在 i64 范围内的 unix 秒（截断小数）。
pub(super) fn epoch_secs(value: f64) -> Option<i64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    format!("{:.0}", value.floor()).parse().ok()
}

/// 服务进程与 tokio 运行时（所有服务共有，USE 视图）：(key, label, unit, `default_chart`)。
pub const SERVICE_RUNTIME_CATALOG: &[(&str, &str, &str, &str)] = &[
    ("process_cpu_cores", "CPU 使用（核）", "cores", "line"),
    ("process_resident_memory_mb", "常驻内存", "MB", "line"),
    ("process_open_fds", "打开文件描述符", "fds", "line"),
    ("tokio_busy_ratio", "Tokio worker 繁忙占比", "%", "line"),
    ("tokio_alive_tasks", "Tokio 存活任务数", "tasks", "line"),
    (
        "tokio_scheduler_lag_p99_ms",
        "Tokio 调度延迟 P99",
        "ms",
        "line",
    ),
];

pub(super) fn metric_catalog_service_runtime() -> Vec<MetricCatalogItem> {
    SERVICE_RUNTIME_CATALOG
        .iter()
        .map(|&(key, label, unit, default_chart)| MetricCatalogItem {
            key,
            label,
            unit,
            default_chart,
            note: None,
        })
        .collect()
}

pub(super) fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}
