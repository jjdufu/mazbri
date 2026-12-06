use super::client::GreptimeDBClient;
use super::components::{
    AppProbe, ComponentGroup, ComponentHealth, ComponentReason, ComponentStatus,
    ProbeInstanceMap, app_status, assemble_components, middleware_probe_metric,
};
use crate::error::{AnalyticsError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
const METRICS_DATABASE: &str = "mazbri_metrics";
#[derive(Debug, Clone, Serialize)]
pub struct ServiceMetricTarget {
    /// 规范服务名（与指标 `service` 标签一致）
    pub key: String,
    /// 中文显示名
    pub name: String,
    /// 指标抓取端口（取自抓取地址）
    pub port: u16,
    /// 主指标抓取地址（兼容单地址调用方）
    pub endpoint: String,
    /// 全部指标抓取地址列表（支持单服务多实例部署）
    pub endpoints: Vec<String>,
}

impl ServiceMetricTarget {
    /// 由单个抓取地址构造，端口从地址解析（缺省按协议取 80/443）。
    ///
    /// # Errors
    ///
    /// 地址不是 `http(s)://host[:port]/...` 形式时返回错误。
    pub fn new(key: String, name: String, endpoint: String) -> Result<Self> {
        Self::with_endpoints(key, name, vec![endpoint])
    }

    /// 由一个或多个抓取地址构造多节点服务目标。
    ///
    /// # Errors
    ///
    /// 列表为空或任一地址不是合法 `http(s)://host[:port]/...` 时返回错误。
    pub fn with_endpoints(key: String, name: String, endpoints: Vec<String>) -> Result<Self> {
        let first = endpoints
            .first()
            .ok_or_else(|| AnalyticsError::Config(format!("服务 {key} 未配置指标抓取地址")))?
            .clone();
        let port = endpoint_port(&first)?;
        for ep in &endpoints[1..] {
            let _ = endpoint_port(ep)?;
        }
        Ok(Self {
            key,
            name,
            port,
            endpoint: first,
            endpoints,
        })
    }
}

fn endpoint_authority(endpoint: &str) -> Option<String> {
    let (_, rest) = endpoint.split_once("://")?;
    let authority = rest.split('/').next().unwrap_or_default().trim();
    (!authority.is_empty()).then(|| authority.to_owned())
}

fn endpoint_port(endpoint: &str) -> Result<u16> {
    let invalid = || AnalyticsError::Config(format!("无效的指标抓取地址: {endpoint}"));
    let (scheme, rest) = endpoint.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err(invalid());
    }
    match authority.rsplit_once(':') {
        Some((_, port)) => port.parse::<u16>().map_err(|_| invalid()),
        None => match scheme {
            "http" => Ok(80),
            "https" => Ok(443),
            _ => Err(invalid()),
        },
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct MetricCatalogItem {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub default_chart: &'static str,
    /// 口径说明（如“口径待确认”），无则省略
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}
/// 计费链路即时值：积压（outbox + queue）、最老未处理记录年龄、死信、入账延迟 P99。
#[derive(Debug, Clone, Serialize)]
pub struct BillingPipelineOverview {
    pub backlog: f64,
    pub oldest_pending_age_seconds: f64,
    pub dead_letters: f64,
    pub charge_lag_p99_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceNodeInstance {
    /// Prometheus 抓取实例标识（如 `192.168.50.51:9000` 或 `mazbri-cbpro:9000`）
    pub instance: String,
    /// 实例解析出的节点 IP（直连 IP 或容器/K8s DNS 解析结果）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_ip: Option<String>,
    /// 原始指标抓取端点 URL
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub status: ComponentStatus,
    pub health_ok: bool,
    pub ready: Option<bool>,
    pub config_center: Option<bool>,
    pub version: Option<String>,
    pub cpu_cores: Option<f64>,
    pub memory_bytes: Option<f64>,
    pub open_fds: Option<f64>,
    pub tokio_busy: Option<f64>,
    pub db_pool_usage: Option<f64>,
    pub panic_count: Option<f64>,
    pub last_restart_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceHealthRow {
    pub service: String,
    pub name: String,
    pub group: ComponentGroup,
    pub status: ComponentStatus,
    pub reasons: Vec<ComponentReason>,
    pub health_ok: bool,
    pub ready: Option<bool>,
    pub config_center: Option<bool>,
    pub container_running: Option<bool>,
    pub restarts_1h: Option<f64>,
    /// active / (active + idle); absent when both are 0 or metric missing
    pub db_pool_usage: Option<f64>,
    /// 已恢复 panic 累计数（`mazbri_recovered_panics_total`）
    pub panic_count: Option<f64>,
    /// tokio worker 繁忙占比（0–1，busy 秒速率 / worker 数）
    pub tokio_busy: Option<f64>,
    /// 进程或容器启动时间（unix 秒，`process_start_time_seconds` 或 `container_start_time_seconds`）
    pub last_restart_ts: Option<i64>,
    /// `版本 (git_sha)`，来自 `mazbri_build_info`
    pub version: Option<String>,
    /// CPU 使用（核，优先进程指标，回退 cAdvisor 容器指标）
    pub cpu_cores: Option<f64>,
    /// 内存（字节，优先进程常驻内存，回退 cAdvisor 容器 working set）
    pub memory_bytes: Option<f64>,
    /// 打开的文件描述符数
    pub open_fds: Option<f64>,
    /// 期望/已发现的总实例节点数
    pub total_instances: usize,
    /// 当前健康在线的实例节点数
    pub healthy_instances: usize,
    /// 单实例节点明细列表（含节点 IP 与独立运行时指标）
    pub instances: Vec<ServiceNodeInstance>,
}

#[derive(Debug, Clone)]
pub(super) struct AppRuntimeSnapshot {
    health_ok: bool,
    ready: Option<bool>,
    config_center: Option<bool>,
    under_replicated: bool,
    db_pool_usage: Option<f64>,
    panic_count: Option<f64>,
    tokio_busy: Option<f64>,
    last_restart_ts: Option<i64>,
    version: Option<String>,
    cpu_cores: Option<f64>,
    memory_bytes: Option<f64>,
    open_fds: Option<f64>,
    total_instances: usize,
    healthy_instances: usize,
    instances: Vec<ServiceNodeInstance>,
}

/// Overview 时间窗（绝对区间，Unix 秒；与趋势图、TopN 同一窗口）。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct OverviewWindow {
    pub start: i64,
    pub end: i64,
    pub lookback_secs: u64,
}

/// 业务流量 KPI（网关代理请求口径）。
///
/// 无样本（`sample_count = 0`）时率/延迟为 `null`；有样本但没有任何错误序列时错误率为 0。
#[derive(Debug, Clone, Serialize)]
pub struct TrafficKpis {
    pub sample_count: u64,
    /// 窗口平均 QPS（次/秒）。
    pub qps: Option<f64>,
    /// 成功率（%，result = ok）。
    pub success_rate: Option<f64>,
    /// 业务错误率（%，result != ok）。
    pub error_rate: Option<f64>,
    pub error_rate_4xx: Option<f64>,
    pub error_rate_5xx: Option<f64>,
    pub p50_latency_ms: Option<f64>,
    pub p95_latency_ms: Option<f64>,
    pub p99_latency_ms: Option<f64>,
    /// 限流拒绝速率（次/秒，窗口平均）。
    pub rate_limit_rejections_per_sec: f64,
}

/// 实时状态：在当前时刻求值（近 [`REALTIME_LOOKBACK_SECS`] 秒），不随所选时间窗变化。
#[derive(Debug, Clone, Serialize)]
pub struct RealtimeStatus {
    pub eval_at: i64,
    pub lookback_secs: u64,
    pub traffic: TrafficKpis,
    pub active_connections: f64,
    pub proxy_active_connections: f64,
    pub circuit_breaker_open_count: f64,
    /// 计费链路健康（billing 自出指标）；mgmt 对观察者省略。
    pub billing_pipeline: BillingPipelineOverview,
    /// 证书最短到期天数；mgmt 仅对超管保留。
    pub cert_min_expiry_days: f64,
}

/// Dashboard 概览：`traffic` 跟所选时间窗；`realtime` / `components` 为当前时刻。
#[derive(Debug, Clone, Serialize)]
pub struct MetricOverview {
    pub window: OverviewWindow,
    pub traffic: TrafficKpis,
    pub realtime: RealtimeStatus,
    /// 组件健康（应用服务 / 中间件 / 观测组件），异常在前。
    pub components: Vec<ComponentHealth>,
    /// 是否已接入错误预算快照。
    pub error_budget_connected: bool,
    /// 主 SLO 剩余错误预算比例（有数据时）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_budget_remaining: Option<f64>,
    /// 主 SLO 名称。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_budget_slo: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct MetricQueryParams {
    pub metric: String,
    /// 起始时间（Unix 秒）
    pub start: i64,
    /// 结束时间（Unix 秒）
    pub end: i64,
    /// 步长（秒）；缺省按范围自适应
    #[serde(default)]
    pub step: Option<i64>,
    #[serde(default)]
    pub service: Option<String>,
    /// 可选节点实例过滤（如 `192.168.50.51:9000` 或 `mazbri-cbpro:9000`）
    #[serde(default)]
    pub instance: Option<String>,
}

/// 单次时序查询允许的最大采样区间数 `(end - start) / step <= 1500`。
pub const MAX_TIMESERIES_POINTS: u64 = 1_500;

/// 校验并解析时序步长：`end <= start`、`step <= 0` 或采样点数超 1500 时返回错误。
///
/// # Errors
///
/// 时间窗或步长越界时返回描述字符串（由 Handler 映射为 HTTP `400`）。
pub fn resolve_timeseries_step(
    start: i64,
    end: i64,
    step: Option<i64>,
) -> std::result::Result<u64, String> {
    if start >= end {
        return Err("start 必须小于 end".to_string());
    }
    let range_secs = u64::try_from(end - start).map_err(|_| "时间窗跨度无效".to_string())?;
    let resolved = match step {
        Some(raw) if raw <= 0 => return Err("step 必须大于 0".to_string()),
        Some(raw) => u64::try_from(raw).map_err(|_| "step 必须大于 0".to_string())?,
        None => auto_step(range_secs),
    };
    let points = range_secs.div_ceil(resolved);
    if points > MAX_TIMESERIES_POINTS {
        return Err(format!(
            "采样点数过多（{points} > {MAX_TIMESERIES_POINTS}），请增大 step 或缩小查询时间窗"
        ));
    }
    Ok(resolved)
}
#[derive(Debug, Clone, Serialize)]
pub struct MetricDataPoint {
    pub timestamp: i64,
    pub value: f64,
}
/// One labelled time series returned by a range query.
#[derive(Debug, Clone, Serialize)]
pub struct MetricSeriesData {
    pub labels: BTreeMap<String, String>,
    pub points: Vec<MetricDataPoint>,
}
#[derive(Debug, Clone, Serialize)]
pub struct MetricSeries {
    pub metric: String,
    pub label: String,
    pub unit: String,
    pub series: Vec<MetricSeriesData>,
}
#[derive(Debug, Deserialize)]
struct PrometheusEnvelope {
    status: String,
    data: Option<PrometheusData>,
    error: Option<String>,
}
#[derive(Debug, Deserialize)]
struct PrometheusData {
    result: Vec<PrometheusResult>,
}
#[derive(Debug, Deserialize)]
struct PrometheusResult {
    #[serde(default)]
    metric: BTreeMap<String, String>,
    #[serde(default)]
    value: Option<(serde_json::Value, serde_json::Value)>,
    #[serde(default)]
    values: Option<Vec<(serde_json::Value, serde_json::Value)>>,
}


/// `PromQL` `increase` 样本数 → u64；非有限或 ≤0 视为无样本。
fn sample_count_from_increase(raw: Option<f64>) -> u64 {
    raw.filter(|v| v.is_finite() && *v > 0.0)
        .map_or(0, |v| mazbri_core::num::f64_to_u64(v.round().max(0.0)))
}

/// 流量 KPI 原始读数（未按样本数门控）。
struct RawTraffic {
    qps: Option<f64>,
    success_rate: Option<f64>,
    error_rate: Option<f64>,
    error_rate_4xx: Option<f64>,
    error_rate_5xx: Option<f64>,
    p50: Option<f64>,
    p95: Option<f64>,
    p99: Option<f64>,
    sample_raw: Option<f64>,
    rate_limit_rejections_per_sec: f64,
}

/// 无样本时率/延迟一律 `None`（禁止 0% 冒充）；有样本时错误率缺序列 = 没有错误 = 0。
fn gate_traffic(raw: &RawTraffic) -> TrafficKpis {
    let sample_count = sample_count_from_increase(raw.sample_raw);
    let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
    let has = sample_count > 0;
    let rate = |v: Option<f64>| if has { finite(v) } else { None };
    let error = |v: Option<f64>| if has { Some(finite(v).unwrap_or(0.0)) } else { None };
    let ms = |v: Option<f64>| rate(v).map(|x| x * 1000.0);
    TrafficKpis {
        sample_count,
        qps: rate(raw.qps),
        success_rate: rate(raw.success_rate),
        error_rate: error(raw.error_rate),
        error_rate_4xx: error(raw.error_rate_4xx),
        error_rate_5xx: error(raw.error_rate_5xx),
        p50_latency_ms: ms(raw.p50),
        p95_latency_ms: ms(raw.p95),
        p99_latency_ms: ms(raw.p99),
        rate_limit_rejections_per_sec: finite_or_zero(raw.rate_limit_rejections_per_sec),
    }
}

/// 校验 overview 时间窗：`OVERVIEW_MIN_SECS ≤ end - start ≤ OVERVIEW_MAX_SECS`，不截断。
fn overview_window(start: i64, end: i64) -> Result<OverviewWindow> {
    let span = u64::try_from(end.saturating_sub(start)).unwrap_or(0);
    if !(OVERVIEW_MIN_SECS..=OVERVIEW_MAX_SECS).contains(&span) {
        return Err(AnalyticsError::Config(format!(
            "时间窗须在 {OVERVIEW_MIN_SECS}s 到 {OVERVIEW_MAX_SECS}s 之间"
        )));
    }
    Ok(OverviewWindow { start, end, lookback_secs: span })
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl GreptimeDBClient {
    /// Dashboard 概览：`traffic` 在 `[start, end]` 上聚合（窗口终点求值），
    /// `realtime` 与 `components` 在当前时刻求值。
    ///
    /// # Errors
    ///
    /// 时间窗非法（[`OVERVIEW_MIN_SECS`]–[`OVERVIEW_MAX_SECS`] 之外）或底层查询失败时返回错误。
    pub async fn query_metrics_overview(&self, start: i64, end: i64) -> Result<MetricOverview> {
        let window = overview_window(start, end)?;
        let cache_key = ((window.start / 15) * 15, (window.end / 15) * 15);
        let cached = self
            .caches
            .overview
            .try_get_with(cache_key, async {
                let res = self
                    .with_query_timeout(
                        "metrics_overview",
                        Box::pin(async move {
                            let eval_at = now_unix();
                            let (traffic, now_traffic, realtime, components, budget) = tokio::try_join!(
                                self.fetch_traffic(window.lookback_secs, Some(window.end)),
                                self.fetch_traffic(REALTIME_LOOKBACK_SECS, None),
                                self.fetch_realtime_gauges(),
                                self.load_components(),
                                async { Ok(self.load_error_budget_snapshot().await) },
                            )?;
                            let (billing_pipeline, active, proxy_active, breakers, cert_days) =
                                realtime;
                            let (error_budget_slo, error_budget_remaining) = budget;
                            Ok(MetricOverview {
                                window,
                                traffic: gate_traffic(&traffic),
                                realtime: RealtimeStatus {
                                    eval_at,
                                    lookback_secs: REALTIME_LOOKBACK_SECS,
                                    traffic: gate_traffic(&now_traffic),
                                    active_connections: active,
                                    proxy_active_connections: proxy_active,
                                    circuit_breaker_open_count: breakers,
                                    billing_pipeline,
                                    cert_min_expiry_days: cert_days,
                                },
                                components,
                                error_budget_connected: error_budget_remaining.is_some(),
                                error_budget_remaining,
                                error_budget_slo,
                            })
                        }),
                    )
                    .await?;
                Ok::<_, AnalyticsError>(std::sync::Arc::new(res))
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

    async fn load_component_snapshots_cached(
        &self,
    ) -> Result<std::sync::Arc<super::client::ComponentSnapshotTuple>> {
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
    async fn load_components(&self) -> Result<Vec<ComponentHealth>> {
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

    /// 并行拉取流量 KPI 原始读数（单轮 4 条 `PromQL` 合并求值）；`eval_at = None` 为当前时刻。
    async fn fetch_traffic(&self, w: u64, eval_at: Option<i64>) -> Result<RawTraffic> {
        let rates_q = format!("sum by (result, status) (rate(api_proxy_requests_total[{w}s]))");
        let buckets_q =
            format!("sum by (le) (rate(api_proxy_duration_seconds_bucket[{w}s]))");
        let ratelimit_q =
            format!(r#"sum(rate(gateway_ratelimit_decisions_total{{decision="deny"}}[{w}s]))"#);
        let sample_q = format!("sum(increase(api_proxy_requests_total[{w}s]))");
        let (rate_series, bucket_series, sample_raw, rate_limit_rejections_per_sec) =
            Box::pin(async {
                tokio::try_join!(
                    self.query_instant_vector_at(&rates_q, eval_at),
                    self.query_instant_vector_at(&buckets_q, eval_at),
                    self.prometheus_instant_value_opt_at(&sample_q, eval_at),
                    self.prometheus_instant_value_at(&ratelimit_q, eval_at),
                )
            })
            .await?;
        let (qps, success_rate, error_rate, error_rate_4xx, error_rate_5xx) =
            summarize_request_rates(&rate_series);
        let p50 = compute_histogram_quantile(0.50, &bucket_series);
        let p95 = compute_histogram_quantile(0.95, &bucket_series);
        let p99 = compute_histogram_quantile(0.99, &bucket_series);
        Ok(RawTraffic {
            qps,
            success_rate,
            error_rate,
            error_rate_4xx,
            error_rate_5xx,
            p50,
            p95,
            p99,
            sample_raw,
            rate_limit_rejections_per_sec,
        })
    }

    /// 当前时刻的仪表类读数：(计费链路, 活跃连接, 代理连接, 熔断打开数, 证书最短天数)。
    async fn fetch_realtime_gauges(
        &self,
    ) -> Result<(BillingPipelineOverview, f64, f64, f64, f64)> {
        tokio::try_join!(
            self.query_billing_pipeline_overview(REALTIME_LOOKBACK_SECS),
            self.prometheus_instant_value_at("sum(active_connections)", None),
            self.prometheus_instant_value_at("sum(active_proxy_connections)", None),
            self.prometheus_instant_value_at(
                "count(max by (channel_code, name) (circuit_breaker_state) == 2)",
                None
            ),
            self.prometheus_instant_value_at("min(cert_min_expiry_days)", None),
        )
    }

    async fn load_error_budget_snapshot(&self) -> (Option<String>, Option<f64>) {
        let budget_series = self
            .query_instant_vector("mazbri_slo_error_budget_remaining")
            .await
            .unwrap_or_default();
        budget_series
            .into_iter()
            .next()
            .map_or((None, None), |(labels, v)| (labels.get("slo").cloned(), Some(v)))
    }

    async fn query_billing_pipeline_overview(&self, w: u64) -> Result<BillingPipelineOverview> {
        let lag_q = format!(
            "histogram_quantile(0.99, sum by (le) (rate(billing_charge_lag_seconds_bucket[{w}s])))"
        );
        let (backlog, oldest_pending_age_seconds, dead_letters, lag_p99) = tokio::try_join!(
            self.prometheus_instant_value_at("sum(billing_outbox_pending)", None),
            self.prometheus_instant_value_at("max(billing_oldest_pending_age_seconds)", None),
            self.prometheus_instant_value_at("sum(billing_dead_letters)", None),
            self.prometheus_instant_value_at(&lag_q, None),
        )?;
        Ok(BillingPipelineOverview {
            backlog,
            oldest_pending_age_seconds,
            dead_letters,
            charge_lag_p99_ms: finite_or_zero(lag_p99) * 1000.0,
        })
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
        let components = assemble_components(
            &self.service_targets,
            &apps,
            &versions,
            probes,
            containers,
        );

        let mut middleware_insts = build_middleware_instances(
            &components,
            probe_instances,
            containers,
            &self.http_url,
        );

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
        let panics = self
            .query_instant_vector("sum by (service, instance) (mazbri_recovered_panics_total)");
        let busy_query = format!(
            "sum by (service, instance) (rate(tokio_worker_busy_seconds_total[{window}s])) / (sum by (service, instance) (tokio_workers) > 0)"
        );
        let busy = self.query_instant_vector(&busy_query);
        let started =
            self.query_instant_vector("max by (service, instance) (process_start_time_seconds)");
        let cpu_query =
            format!("sum by (service, instance) (rate(process_cpu_seconds_total[{window}s]))");
        let cpu = self.query_instant_vector(&cpu_query);
        let memory = self
            .query_instant_vector("sum by (service, instance) (process_resident_memory_bytes)");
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
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn query_metric_series(&self, params: &MetricQueryParams) -> Result<MetricSeries> {
        let metric = metric_catalog()
            .into_iter()
            .find(|item| item.key == params.metric)
            .ok_or_else(|| {
                AnalyticsError::Config(format!("Unsupported metric: {}", params.metric))
            })?;
        let step = resolve_timeseries_step(params.start, params.end, params.step)
            .map_err(AnalyticsError::Config)?;
        let align = i64::try_from(step.max(5)).unwrap_or(5);
        let b_start = (params.start / align) * align;
        let b_end = (params.end / align) * align;
        let cache_key = format!(
            "{}:{b_start}:{b_end}:{step}:{}:{}",
            params.metric,
            params.service.as_deref().unwrap_or(""),
            params.instance.as_deref().unwrap_or(""),
        );
        let cache = if step >= 300 {
            &self.caches.timeseries_long
        } else {
            &self.caches.timeseries_short
        };
        let cached = cache
            .try_get_with(cache_key, async {
                let res = self
                    .with_query_timeout("metrics_timeseries", async {
                        let query = build_metric_query_with_instance(
                            metric.key,
                            params.service.as_deref(),
                            params.instance.as_deref(),
                            &self.service_targets,
                            rate_window(step),
                            &self.container_scope,
                        )?;
                        let mut series = self
                            .prometheus_range_values(&query, params.start, params.end, step)
                            .await?;
                        if matches!(
                            params.metric.as_str(),
                            "p50_latency_ms" | "p95_latency_ms" | "p99_latency_ms"
                        ) {
                            for point in series.iter_mut().flat_map(|s| s.points.iter_mut()) {
                                point.value *= 1000.0;
                            }
                        }
                        Ok(MetricSeries {
                            metric: metric.key.to_string(),
                            label: metric.label.to_string(),
                            unit: metric.unit.to_string(),
                            series,
                        })
                    })
                    .await?;
                Ok::<_, AnalyticsError>(std::sync::Arc::new(res))
            })
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if msg.starts_with("配置错误:") {
                    AnalyticsError::Config(msg.trim_start_matches("配置错误: ").to_string())
                } else if msg.contains("超时") || msg.contains("timed out") {
                    AnalyticsError::QueryTimeout(msg)
                } else {
                    AnalyticsError::GreptimeDB(msg)
                }
            })?;
        Ok((*cached).clone())
    }
    #[must_use]
    pub fn metric_services(&self) -> Vec<ServiceMetricTarget> {
        self.service_targets.clone()
    }
    #[must_use]
    pub fn metric_catalog(&self) -> Vec<MetricCatalogItem> {
        metric_catalog()
    }
    /// `eval_at` 为 Unix 秒时带 Prometheus `time=`，使跟窗 KPI 在窗终点求值。
    async fn prometheus_instant_value_opt_at(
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

    async fn prometheus_instant_value_at(&self, query: &str, eval_at: Option<i64>) -> Result<f64> {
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
    async fn prometheus_range_values(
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
fn range_series(result: PrometheusResult) -> MetricSeriesData {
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
fn metric_catalog_core() -> Vec<MetricCatalogItem> {
    vec![
        MetricCatalogItem {
            key: "qps",
            label: "业务 QPS",
            unit: "req/s",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "service_qps",
            label: "服务 QPS（不含探活）",
            unit: "req/s",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "service_error_rate",
            label: "服务 5xx 错误率（不含探活）",
            unit: "%",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "error_rate",
            label: "业务错误率",
            unit: "%",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "error_rate_4xx",
            label: "4xx 错误率",
            unit: "%",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "error_rate_5xx",
            label: "5xx 错误率",
            unit: "%",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "p50_latency_ms",
            label: "P50 延迟",
            unit: "ms",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "p95_latency_ms",
            label: "P95 延迟",
            unit: "ms",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "p99_latency_ms",
            label: "P99 延迟",
            unit: "ms",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "active_connections",
            label: "活跃连接",
            unit: "conn",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "ratelimit_rejections",
            label: "限流拒绝",
            unit: "ops/s",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "cert_min_expiry_days",
            label: "证书最短到期",
            unit: "days",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "route_reload_lag_seconds",
            label: "路由生效延迟（变更写入到网关应用）",
            unit: "s",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "ratelimit_snapshot_age_seconds",
            label: "限流快照距上次成功同步",
            unit: "s",
            default_chart: "line",
            note: None,
        },
    ]
}

/// 服务 → `版本 (git_sha)`；同一服务多条序列（滚动发布期间）取版本号最大的一条。
type VectorRows = Vec<(BTreeMap<String, String>, f64)>;
type ServiceInstMap<T> = BTreeMap<(String, String), T>;

struct AppVectorInputs {
    health: VectorRows,
    ready: VectorRows,
    config: VectorRows,
    active: VectorRows,
    idle: VectorRows,
    panics: VectorRows,
    busy: VectorRows,
    started: VectorRows,
    cpu: VectorRows,
    memory: VectorRows,
    fds: VectorRows,
    build: VectorRows,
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
    host.parse::<std::net::IpAddr>().ok().map(|ip| ip.to_string())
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

fn build_instance_versions(
    build: &[(BTreeMap<String, String>, f64)],
) -> ServiceInstMap<String> {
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

    fn collect_target_instances(&self, target: &ServiceMetricTarget) -> BTreeMap<String, Option<String>> {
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

fn sum_opt_metric(instances: &[ServiceNodeInstance], f: impl Fn(&ServiceNodeInstance) -> Option<f64>) -> Option<f64> {
    let mut acc: Option<f64> = None;
    for item in instances {
        if let Some(v) = f(item) {
            acc = Some(acc.unwrap_or(0.0) + v);
        }
    }
    acc
}

fn assemble_app_runtime_snapshots(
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
    containers: &super::components::ContainerReadings,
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
                    last_restart_ts: containers.running.get(&comp.key).and_then(|v| epoch_secs(*v)),
                });
            }
        } else if comp.key == "greptimedb"
            && let Some(auth) = endpoint_authority(greptime_http_url)
        {
            let inst_ok = matches!(comp.status, ComponentStatus::Green | ComponentStatus::Yellow);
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
                last_restart_ts: containers.running.get(&comp.key).and_then(|v| epoch_secs(*v)),
            });
        } else if let Some(names) = containers.instances.get(&comp.key) {
            let count_f64 = f64::from(u32::try_from(names.len().max(1)).unwrap_or(1));
            for name in names {
                let clean = name.trim_start_matches('/').to_owned();
                let inst_ok = matches!(comp.status, ComponentStatus::Green | ComponentStatus::Yellow);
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
                    last_restart_ts: containers.running.get(&comp.key).and_then(|v| epoch_secs(*v)),
                });
            }
        }
        if !list.is_empty() {
            out.insert(comp.key.clone(), list);
        }
    }
    out
}

fn build_versions(build: Vec<(BTreeMap<String, String>, f64)>) -> BTreeMap<String, String> {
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
fn epoch_secs(value: f64) -> Option<i64> {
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

fn metric_catalog_service_runtime() -> Vec<MetricCatalogItem> {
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


/// 步骤 19：数据管道 / 中间件 / 主机与容器（步骤 13 已采集的指标）。
/// 容器名标签：compose 来自 cAdvisor docker 白名单（`name` / compose service 标签）；
/// 裸 k8s 来自 kubelet cAdvisor（kubernetes pod/container 标签）。
/// 查询侧要求至少有 name（docker）或 k8s container 名，丢掉仅有 id 的序列，避免图例短 hex。
/// 同时兼容 Docker cgroupfs 驱动（`/docker/<id>`）与 systemd cgroup 驱动（`/system.slice/docker-<id>.scope`）。
const CONTAINER_DOCKER_FILTER: &str =
    r#"id=~"/docker/.+|/system\\.slice/docker-.+",name!="""#;
const CONTAINER_K8S_FILTER: &str =
    r#"id=~"/kubepods.*|/cri-containerd.*",container_label_io_kubernetes_container_name!="""#;
/// 明细排障（含 id）；默认图例用下方聚合 BY，避免多副本刷屏。
/// 默认汇总：compose service / k8s pod+container（勿双采同一容器的 docker+kubelet cAdvisor）。
/// 默认聚合：compose 服务 / k8s pod+container（不含 id，避免多副本行爆炸）。
pub(super) const CONTAINER_BY: &str = "container_label_com_docker_compose_service, container_label_io_kubernetes_pod_name, container_label_io_kubernetes_container_name";
/// 明细：含 name/image/id，供单容器排障（默认查询不用，避免双采重复计数）。
const CONTAINER_BY_DETAIL: &str = "name, image, container_label_com_docker_compose_service, container_label_io_kubernetes_pod_name, container_label_io_kubernetes_container_name, id";

#[inline]
fn container_group_by(detail: bool) -> &'static str {
    if detail {
        CONTAINER_BY_DETAIL
    } else {
        CONTAINER_BY
    }
}
const FS_FILTER: &str = r#"filesystem=~"ext4|xfs|overlay",mountpoint!~"/etc/(hosts|hostname|resolv\\.conf)|/(proc|sys|dev|run)($|/.*)""#;

/// 容器指标隔离范围：避免同宿主机其它 Docker Compose 项目或 K8s 命名空间的容器混入。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ContainerScope {
    pub(super) compose_project: Option<String>,
    pub(super) k8s_namespace: Option<String>,
}

impl ContainerScope {
    pub(super) fn from_config(config: &crate::config::GreptimeDBConfig) -> Self {
        let normalize = |raw: &str| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        Self {
            compose_project: normalize(&config.container_compose_project),
            k8s_namespace: config.container_k8s_namespace.as_deref().and_then(normalize),
        }
    }

    fn docker_filter(&self) -> String {
        match &self.compose_project {
            Some(project) => format!(
                r#"{CONTAINER_DOCKER_FILTER},container_label_com_docker_compose_project="{project}""#
            ),
            None => CONTAINER_DOCKER_FILTER.to_string(),
        }
    }

    fn k8s_filter(&self) -> String {
        match &self.k8s_namespace {
            Some(ns) => format!(
                r#"{CONTAINER_K8S_FILTER},container_label_io_kubernetes_pod_namespace="{ns}""#
            ),
            None => CONTAINER_K8S_FILTER.to_string(),
        }
    }
}

/// 单侧容器序列（docker 或 k8s identity 过滤）。
fn container_side(metric: &str, filter: &str, selectors_suffix: &str) -> String {
    format!("{metric}{{{filter}{selectors_suffix}}}")
}

/// `metric{docker} or metric{k8s}`（gauge / 裸序列用；**不可**再包进 rate/changes/increase）。
pub(super) fn container_or(
    metric: &str,
    scope: &ContainerScope,
    selectors_suffix: &str,
) -> String {
    format!(
        "{} or {}",
        container_side(metric, &scope.docker_filter(), selectors_suffix),
        container_side(metric, &scope.k8s_filter(), selectors_suffix),
    )
}

/// Greptime 不接受 `rate(a or b[w])`，须写成 `rate(a[w]) or rate(b[w])`。
pub(super) fn container_rate_or(
    metric: &str,
    window: u64,
    scope: &ContainerScope,
    selectors_suffix: &str,
) -> String {
    format!(
        "rate({}[{window}s]) or rate({}[{window}s])",
        container_side(metric, &scope.docker_filter(), selectors_suffix),
        container_side(metric, &scope.k8s_filter(), selectors_suffix),
    )
}

pub(super) fn container_changes_or(
    metric: &str,
    window: u64,
    scope: &ContainerScope,
    selectors_suffix: &str,
) -> String {
    format!(
        "changes({}[{window}s]) or changes({}[{window}s])",
        container_side(metric, &scope.docker_filter(), selectors_suffix),
        container_side(metric, &scope.k8s_filter(), selectors_suffix),
    )
}

fn container_increase_or(
    metric: &str,
    window: u64,
    scope: &ContainerScope,
    selectors_suffix: &str,
) -> String {
    format!(
        "increase({}[{window}s]) or increase({}[{window}s])",
        container_side(metric, &scope.docker_filter(), selectors_suffix),
        container_side(metric, &scope.k8s_filter(), selectors_suffix),
    )
}

const INFRA_CATALOG: &[(&str, &str, &str, &str)] = &[
    // 9.1 数据管道
    (
        "vector_events_received",
        "Vector 接收事件速率（按 component）",
        "events/s",
        "line",
    ),
    (
        "vector_events_sent",
        "Vector 发送事件速率（按 component）",
        "events/s",
        "line",
    ),
    (
        "vector_component_errors",
        "Vector 组件错误速率（按 component）",
        "ops/s",
        "line",
    ),
    (
        "vector_buffer_usage_ratio",
        "Vector buffer 使用率（按 buffer）",
        "%",
        "line",
    ),
    (
        "redpanda_topic_bytes",
        "Redpanda topic 字节吞吐（按 topic / request）",
        "B/s",
        "line",
    ),
    (
        "redpanda_consumer_lag",
        "Redpanda consumer group lag",
        "msgs",
        "line",
    ),
    (
        "clickhouse_inserted_rows",
        "ClickHouse 写入行速率",
        "rows/s",
        "line",
    ),
    (
        "clickhouse_kafka_errors",
        "ClickHouse Kafka 消费错误速率",
        "ops/s",
        "line",
    ),
    (
        "clickhouse_parts_active",
        "ClickHouse 活跃 parts",
        "parts",
        "line",
    ),
    (
        "clickhouse_merges",
        "ClickHouse 正在 merge 数",
        "merges",
        "line",
    ),
    (
        "clickhouse_query_time_ms",
        "ClickHouse 查询耗时速率（折算 ms/s）",
        "ms/s",
        "line",
    ),
    (
        "greptime_write_rows",
        "GreptimeDB 写入行速率",
        "rows/s",
        "line",
    ),
    (
        "greptime_promql_query_p99_ms",
        "GreptimeDB PromQL 查询 P99",
        "ms",
        "line",
    ),
    // 9.2 中间件
    ("pg_up", "PostgreSQL 在线状态", "", "line"),
    ("pg_connections", "PostgreSQL 连接数（按 datname）", "conn", "line"),
    ("pg_max_connections", "PostgreSQL 最大连接上限", "conn", "line"),
    ("pg_tps", "PostgreSQL TPS（commit+rollback）", "tps", "line"),
    ("pg_cache_hit_ratio", "PostgreSQL 缓存命中率", "%", "line"),
    ("pg_deadlocks", "PostgreSQL 死锁速率", "ops/s", "line"),
    (
        "pg_slow_query_seconds",
        "PostgreSQL 语句累计耗时速率（按 datname）",
        "s/s",
        "line",
    ),
    ("pg_database_size_mb", "PostgreSQL 库大小", "MB", "line"),
    ("redis_up", "Redis 在线状态", "", "line"),
    ("redis_memory_mb", "Redis 已用内存", "MB", "line"),
    ("redis_hit_ratio", "Redis 命中率", "%", "line"),
    ("redis_commands", "Redis 命令速率", "ops/s", "line"),
    ("redis_connected_clients", "Redis 连接数", "conn", "line"),
    ("redis_evicted_keys", "Redis 逐出 key 速率", "keys/s", "line"),
    ("redis_keyspace_keys", "Redis keyspace keys", "keys", "line"),
    (
        "clickhouse_disk_usage_ratio",
        "ClickHouse 日志盘使用率",
        "%",
        "line",
    ),
    (
        "redpanda_partitions",
        "Redpanda 分区数",
        "partitions",
        "line",
    ),
    (
        "redpanda_under_replicated",
        "Redpanda under-replicated 分区",
        "partitions",
        "line",
    ),
    ("redpanda_disk_free_bytes", "Redpanda 磁盘剩余", "B", "line"),
    (
        "greptime_memory_usage_mb",
        "GreptimeDB cgroup 内存",
        "MB",
        "line",
    ),
    // 9.3 主机与容器
    ("host_cpu_usage_ratio", "主机 CPU 使用率", "%", "line"),
    ("host_load1", "主机 load1", "load", "line"),
    ("host_memory_usage_ratio", "主机内存使用率", "%", "line"),
    (
        "host_filesystem_usage_ratio",
        "主机磁盘使用率（ext4/xfs/overlay）",
        "%",
        "line",
    ),
    ("host_disk_read_bytes", "主机磁盘读吞吐", "B/s", "line"),
    ("host_disk_write_bytes", "主机磁盘写吞吐", "B/s", "line"),
    ("host_network_rx_bytes", "主机网络收吞吐", "B/s", "line"),
    ("host_network_tx_bytes", "主机网络发吞吐", "B/s", "line"),
    ("container_cpu_cores", "容器 CPU（核）", "cores", "line"),
    ("container_memory_mb", "容器内存 working set", "MB", "line"),
    (
        "container_restarts",
        "容器重启次数（start_time 变化；cAdvisor 无 RestartCount）",
        "restarts",
        "line",
    ),
    ("container_oom_events", "容器 OOM 事件", "events", "line"),
    ("container_fs_usage_mb", "容器文件系统用量（containerd snapshotter 下常无 per-container 序列，页面已隐藏）", "MB", "line"),
    (
        "container_network_rx_bytes",
        "容器网络收吞吐",
        "B/s",
        "line",
    ),
    (
        "container_network_tx_bytes",
        "容器网络发吞吐",
        "B/s",
        "line",
    ),
];

fn metric_catalog_infra() -> Vec<MetricCatalogItem> {
    INFRA_CATALOG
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

fn infra_query(metric: &str, window: u64, scope: &ContainerScope) -> Option<String> {
    infra_query_pipeline(metric, window)
        .or_else(|| infra_query_middleware(metric, window))
        .or_else(|| infra_query_host(metric, window))
        .or_else(|| infra_query_container(metric, window, scope))
}

fn infra_query_pipeline(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "vector_events_received" => format!(
            "sum by (component_id, component_kind) (rate(vector_component_received_events_total[{window}s]))"
        ),
        "vector_events_sent" => format!(
            "sum by (component_id, component_kind) (rate(vector_component_sent_events_total[{window}s]))"
        ),
        "vector_component_errors" => format!(
            "sum by (component_id, component_kind) (rate(vector_component_errors_total[{window}s]))"
        ),
        "vector_buffer_usage_ratio" => {
            "100 * max by (buffer_id, component_id) (vector_buffer_size_bytes / (vector_buffer_max_size_bytes > 0))".to_string()
        }
        "redpanda_topic_bytes" => format!(
            "sum by (redpanda_topic, redpanda_request) (rate(redpanda_kafka_request_bytes_total[{window}s]))"
        ),
        "redpanda_consumer_lag" => {
            "max by (redpanda_group) (redpanda_kafka_consumer_group_lag_sum)".to_string()
        }
        "clickhouse_inserted_rows" => {
            format!("sum(rate(ClickHouseProfileEvents_InsertedRows[{window}s]))")
        }
        "clickhouse_kafka_errors" => format!(
            "sum(rate(ClickHouseProfileEvents_KafkaConsumerErrors[{window}s]))"
        ),
        "clickhouse_parts_active" => "max(ClickHouseMetrics_PartsActive)".to_string(),
        "clickhouse_merges" => "max(ClickHouseMetrics_Merge)".to_string(),
        "clickhouse_query_time_ms" => format!(
            "sum(rate(ClickHouseProfileEvents_QueryTimeMicroseconds[{window}s])) / 1000"
        ),
        "greptime_write_rows" => {
            format!("sum(rate(greptime_mito_write_rows_total[{window}s]))")
        }
        "greptime_promql_query_p99_ms" => format!(
            "histogram_quantile(0.99, sum by (le) (rate(greptime_frontend_promql_query_metrics_elapsed_bucket[{window}s]))) * 1000"
        ),
        _ => return None,
    })
}

fn infra_query_middleware(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "pg_up" => "max(pg_up)".to_string(),
        "pg_connections" => {
            "sum by (datname) (pg_stat_database_numbackends)".to_string()
        }
        "pg_max_connections" => "max(pg_settings_max_connections)".to_string(),
        "pg_tps" => format!(
            "sum(rate(pg_stat_database_xact_commit[{window}s])) + sum(rate(pg_stat_database_xact_rollback[{window}s]))"
        ),
        "pg_cache_hit_ratio" => format!(
            "100 * sum(rate(pg_stat_database_blks_hit[{window}s])) / ((sum(rate(pg_stat_database_blks_hit[{window}s])) + sum(rate(pg_stat_database_blks_read[{window}s]))) > 0)"
        ),
        "pg_deadlocks" => {
            format!("sum(rate(pg_stat_database_deadlocks[{window}s]))")
        }
        "pg_slow_query_seconds" => format!(
            "sum by (datname) (rate(pg_stat_statements_seconds_total[{window}s]))"
        ),
        "pg_database_size_mb" => {
            "sum by (datname) (pg_database_size_bytes) / 1048576".to_string()
        }
        "redis_up" => "max(redis_up)".to_string(),
        "redis_memory_mb" => "max(redis_memory_used_bytes) / 1048576".to_string(),
        "redis_hit_ratio" => format!(
            "100 * sum(rate(redis_keyspace_hits_total[{window}s])) / ((sum(rate(redis_keyspace_hits_total[{window}s])) + sum(rate(redis_keyspace_misses_total[{window}s]))) > 0)"
        ),
        "redis_commands" => {
            format!("sum(rate(redis_commands_processed_total[{window}s]))")
        }
        "redis_connected_clients" => "max(redis_connected_clients)".to_string(),
        "redis_evicted_keys" => {
            format!("sum(rate(redis_evicted_keys_total[{window}s]))")
        }
        "redis_keyspace_keys" => "sum(redis_db_keys)".to_string(),
        "clickhouse_disk_usage_ratio" => {
            "100 * (1 - (ClickHouseAsyncMetrics_FilesystemLogsPathAvailableBytes / (ClickHouseAsyncMetrics_FilesystemLogsPathTotalBytes > 0)))".to_string()
        }
        "redpanda_partitions" => "max(redpanda_cluster_partitions)".to_string(),
        "redpanda_under_replicated" => {
            "max(redpanda_kafka_under_replicated_replicas)".to_string()
        }
        "redpanda_disk_free_bytes" => "min(redpanda_storage_disk_free_bytes)".to_string(),
        "greptime_memory_usage_mb" => {
            "max(greptime_cgroups_memory_usage_bytes) / 1048576".to_string()
        }
        _ => return None,
    })
}

fn infra_query_host(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "host_cpu_usage_ratio" => format!(
            r#"100 * (1 - sum by (host) (rate(host_cpu_seconds_total{{mode="idle"}}[{window}s])) / (sum by (host) (rate(host_cpu_seconds_total[{window}s])) > 0))"#
        ),
        "host_load1" => "max by (host) (host_load1)".to_string(),
        "host_memory_usage_ratio" => {
            "100 * (1 - max by (host) (host_memory_available_bytes) / (max by (host) (host_memory_total_bytes) > 0))".to_string()
        }
        "host_filesystem_usage_ratio" => format!(
            "100 * max by (host, mountpoint) (host_filesystem_used_ratio{{{FS_FILTER}}})"
        ),
        "host_disk_read_bytes" => format!(
            "sum by (host, device) (rate(host_disk_read_bytes_total[{window}s]))"
        ),
        "host_disk_write_bytes" => format!(
            "sum by (host, device) (rate(host_disk_written_bytes_total[{window}s]))"
        ),
        "host_network_rx_bytes" => format!(
            "sum by (host, device) (rate(host_network_receive_bytes_total[{window}s]))"
        ),
        "host_network_tx_bytes" => format!(
            "sum by (host, device) (rate(host_network_transmit_bytes_total[{window}s]))"
        ),
        _ => return None,
    })
}

fn infra_query_container(metric: &str, window: u64, scope: &ContainerScope) -> Option<String> {
    let by = container_group_by(false);
    Some(match metric {
        "container_cpu_cores" => format!(
            "sum by ({by}) ({})",
            container_rate_or("container_cpu_usage_seconds_total", window, scope, "")
        ),
        "container_memory_mb" => format!(
            "sum by ({by}) ({}) / 1048576",
            container_or("container_memory_working_set_bytes", scope, "")
        ),
        "container_restarts" => format!(
            "sum by ({by}) ({})",
            container_changes_or("container_start_time_seconds", window, scope, "")
        ),
        "container_oom_events" => format!(
            "sum by ({by}) ({})",
            container_increase_or("container_oom_events_total", window, scope, "")
        ),
        "container_fs_usage_mb" => format!(
            "sum by ({by}) ({}) / 1048576",
            container_or("container_fs_usage_bytes", scope, "")
        ),
        "container_network_rx_bytes" => format!(
            "sum by ({by}) ({})",
            container_rate_or("container_network_receive_bytes_total", window, scope, "")
        ),
        "container_network_tx_bytes" => format!(
            "sum by ({by}) ({})",
            container_rate_or("container_network_transmit_bytes_total", window, scope, "")
        ),
        _ => return None,
    })
}

fn metric_catalog() -> Vec<MetricCatalogItem> {
    let mut items = metric_catalog_core();
    items.extend(metric_catalog_service_runtime());
    items.extend(metric_catalog_traffic());
    items.extend(metric_catalog_upstream_billing());
    items.extend(metric_catalog_flow_cache());
    items.extend(metric_catalog_business());
    items.extend(metric_catalog_assets());
    items.extend(metric_catalog_infra());
    items
}


/// 步骤 20：限流 / 缓存页面指标目录。
const FLOW_CACHE_CATALOG: &[(&str, &str, &str, &str)] = &[
    ("ratelimit_decisions", "限流决策速率（按 decision/reason/source/degraded）", "ops/s", "line"),
    ("ratelimit_channel_decisions", "渠道限流决策速率", "ops/s", "line"),
    ("ratelimit_snapshot_age_seconds", "限流快照年龄", "s", "line"),
    ("ratelimit_snapshot_refresh", "限流快照刷新速率", "ops/s", "line"),
    ("ratelimit_usage_flush", "限流用量 flush 速率", "ops/s", "line"),
    ("gateway_quota_usage_ratio", "配额使用率（网关本地桶，无 tenant 标签）", "ratio", "line"),
    ("cache_hit_ratio", "缓存命中率 hit/(hit+miss)", "%", "line"),
    ("cache_operations", "缓存操作速率（按 operation/result）", "ops/s", "line"),
    ("cache_operation_p95_ms", "缓存操作 P95 时延", "ms", "line"),
    ("gateway_crypto_cache", "网关 crypto 缓存", "ops/s", "line"),
    ("bypass_config_cache", "bypass 配置缓存", "ops/s", "line"),
];

fn metric_catalog_flow_cache() -> Vec<MetricCatalogItem> {
    FLOW_CACHE_CATALOG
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

fn flow_cache_query(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "ratelimit_decisions" => format!(
            "sum by (decision, reason, source, degraded) (rate(gateway_ratelimit_decisions_total[{window}s]))"
        ),
        "ratelimit_channel_decisions" => format!(
            "sum by (decision, reason) (rate(gateway_channel_ratelimit_decisions_total[{window}s]))"
        ),
        "ratelimit_snapshot_age_seconds" => "max(gateway_ratelimit_snapshot_age_seconds)".to_string(),
        "ratelimit_snapshot_refresh" => format!(
            "sum by (result) (rate(gateway_ratelimit_snapshot_refresh_total[{window}s]))"
        ),
        "ratelimit_usage_flush" => format!(
            "sum by (result) (rate(gateway_ratelimit_usage_flush_total[{window}s]))"
        ),
        "gateway_quota_usage_ratio" => "max by (dimension) (gateway_quota_usage_ratio)".to_string(),
        "cache_hit_ratio" => format!(
            r#"100 * sum(rate(cache_operations_total{{result="hit"}}[{window}s])) / (sum(rate(cache_operations_total{{result=~"hit|miss"}}[{window}s])) > 0)"#
        ),
        "cache_operations" => format!(
            "sum by (operation, result) (rate(cache_operations_total[{window}s]))"
        ),
        "cache_operation_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, operation) (rate(cache_operation_duration_seconds_bucket[{window}s]))) * 1000"
        ),
        "gateway_crypto_cache" => format!(
            "sum by (result) (rate(gateway_crypto_cache_total[{window}s]))"
        ),
        "bypass_config_cache" => format!(
            "sum by (result) (rate(bypass_config_cache_total[{window}s]))"
        ),
        _ => return None,
    })
}


/// 步骤 22：证书 / License / 变更相关指标（12.1 / 12.2）。
const ASSETS_CATALOG: &[(&str, &str, &str, &str)] = &[
    ("cert_active_count", "活跃证书数", "count", "line"),
    ("cert_issuance", "证书签发速率（按 result / type）", "ops/s", "line"),
    ("tls_cert_expiry_days", "TLS 证书剩余天数（按 service）", "days", "line"),
    ("route_reload_total", "路由热更新次数", "ops/s", "line"),
    ("route_version", "网关路由版本", "version", "line"),
    ("connector_publish_total", "连接器发布次数", "ops/s", "line"),
    ("build_info", "服务构建信息（版本 / git_sha）", "info", "line"),
];

fn metric_catalog_assets() -> Vec<MetricCatalogItem> {
    ASSETS_CATALOG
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

fn assets_query(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "cert_active_count" => "max(cert_active_count)".to_string(),
        "cert_issuance" => format!(
            "sum by (result, type) (rate(cert_issuance_total[{window}s]))"
        ),
        "tls_cert_expiry_days" => {
            "(max by (service) (mazbri_tls_cert_expiry_timestamp) - time()) / 86400".to_string()
        }
        "route_reload_total" => format!(
            "sum by (result) (rate(gateway_route_reload_total[{window}s]))"
        ),
        "route_version" => "max(gateway_route_version)".to_string(),
        "connector_publish_total" => format!(
            "sum by (result) (rate(connector_publish_total[{window}s]))"
        ),
        "build_info" => "max by (service, version, git_sha) (mazbri_build_info)".to_string(),
        _ => return None,
    })
}

/// 步骤 12 业务埋点：网关超时 / 重试、鉴权失败、缓存、License、管道新鲜度。
const BUSINESS_CATALOG: &[(&str, &str, &str, &str)] = &[
    (
        "gateway_upstream_timeouts",
        "上游超时速率（按 mode / phase）",
        "ops/s",
        "line",
    ),
    (
        "gateway_retries",
        "网关重试速率（按 mode / reason）",
        "ops/s",
        "line",
    ),
    (
        "auth_failures",
        "鉴权失败速率（按 reason）",
        "ops/s",
        "line",
    ),
    ("cache_entries", "缓存条目数", "entries", "line"),
    ("cache_memory_mb", "缓存占用内存", "MB", "line"),
    ("license_expiry_days", "License 剩余天数", "days", "line"),
    (
        "license_usage_ratio",
        "License 资源消耗占比（按 resource）",
        "%",
        "line",
    ),
    (
        "pipeline_freshness_seconds",
        "数据管道新鲜度（按 store / table）",
        "s",
        "line",
    ),
];

fn metric_catalog_business() -> Vec<MetricCatalogItem> {
    BUSINESS_CATALOG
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

fn business_query(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "gateway_upstream_timeouts" => format!(
            "sum by (mode, phase) (rate(gateway_upstream_timeouts_total[{window}s]))"
        ),
        "gateway_retries" => {
            format!("sum by (mode, reason) (rate(gateway_retry_total[{window}s]))")
        }
        "auth_failures" => format!("sum by (reason) (rate(auth_failures_total[{window}s]))"),
        "cache_entries" => "sum(cache_entries)".to_string(),
        "cache_memory_mb" => "sum(cache_memory_bytes) / 1048576".to_string(),
        "license_expiry_days" => {
            "(max(mazbri_license_expiry_timestamp) - time()) / 86400".to_string()
        }
        "license_usage_ratio" => "100 * max by (resource) (mazbri_license_usage) / (max by (resource) (mazbri_license_limit) > 0)".to_string(),
        "pipeline_freshness_seconds" => {
            "max by (store, table) (mazbri_pipeline_freshness_seconds)".to_string()
        }
        _ => return None,
    })
}

fn metric_catalog_traffic() -> Vec<MetricCatalogItem> {
    vec![
        MetricCatalogItem {
            key: "qps_by_mode",
            label: "业务 QPS（按 mode）",
            unit: "req/s",
            default_chart: "area",
            note: None,
        },
        MetricCatalogItem {
            key: "error_rate_by_mode",
            label: "业务错误率（按 mode）",
            unit: "%",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "p95_latency_ms_by_mode",
            label: "P95 延迟（按 mode）",
            unit: "ms",
            default_chart: "line",
            note: None,
        },
        MetricCatalogItem {
            key: "gateway_platform_local_ms",
            label: "平台本地耗时 P95",
            unit: "ms",
            default_chart: "line",
            note: None,
        },
    ]
}

/// 上游与计费链路指标目录：(key, label, unit, `default_chart`)。
const UPSTREAM_BILLING_CATALOG: &[(&str, &str, &str, &str)] = &[
    (
        "breaker_state",
        "通道熔断状态（0 关 / 1 半开 / 2 开）",
        "state",
        "step",
    ),
    ("cbpro_state", "cbpro 熔断状态", "state", "step"),
    ("cbpro_transitions", "cbpro 状态切换次数", "count", "bar"),
    (
        "cbpro_protection_triggers",
        "cbpro 保护触发速率",
        "ops/s",
        "line",
    ),
    (
        "upstream_attempts",
        "上游尝试速率（按 mode × result）",
        "ops/s",
        "area",
    ),
    (
        "upstream_wait_p95_ms",
        "上游等待 P95（按产品）",
        "ms",
        "line",
    ),
    (
        "h2_streams_in_use",
        "H2 在用流（按 endpoint）",
        "streams",
        "line",
    ),
    (
        "h2_connects",
        "H2 建连次数（按 reason × result）",
        "count",
        "bar",
    ),
    ("h2_errors", "H2 错误速率（按 kind）", "ops/s", "line"),
    ("h2_ready_wait_p95_ms", "H2 就绪等待 P95", "ms", "line"),
    (
        "bypass_upstream_qps",
        "bypass 上游请求速率（按 method × result）",
        "req/s",
        "area",
    ),
    (
        "billing_charge_batches",
        "扣费批次速率（按 result）",
        "ops/s",
        "line",
    ),
    (
        "billing_charge_items",
        "扣费批次条目速率（按 result）",
        "ops/s",
        "area",
    ),
    (
        "billing_outbox_pending",
        "计费积压（按 stage）",
        "rows",
        "line",
    ),
    (
        "billing_oldest_pending_age",
        "最老未处理记录年龄（按 stage）",
        "s",
        "line",
    ),
    (
        "billing_charge_failures",
        "扣费失败速率（按 reason）",
        "ops/s",
        "line",
    ),
    (
        "billing_dead_letters",
        "死信条数（按 stage）",
        "rows",
        "line",
    ),
    ("billing_charge_lag_p50_ms", "入账延迟 P50", "ms", "line"),
    ("billing_charge_lag_p99_ms", "入账延迟 P99", "ms", "line"),
    (
        "billing_deductions",
        "扣费结果速率（按 result）",
        "ops/s",
        "line",
    ),
    (
        "balance_precheck",
        "余额预检速率（按 source × result）",
        "ops/s",
        "area",
    ),
];

fn metric_catalog_upstream_billing() -> Vec<MetricCatalogItem> {
    UPSTREAM_BILLING_CATALOG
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

#[must_use]
pub fn default_service_targets() -> Vec<ServiceMetricTarget> {
    use mazbri_core::ServiceName as S;
    [
        (S::Auth, "认证服务"),
        (S::Billing, "计费服务"),
        (S::Ratelimit, "限流服务"),
        (S::Cache, "缓存服务"),
        (S::Cbpro, "熔断保护服务"),
        (S::CbproExt, "扩展保护服务"),
        (S::Bypass, "旁路服务"),
        (S::Cert, "证书服务"),
        (S::Gateway, "网关服务"),
        (S::Mgmt, "管理服务"),
        (S::Analytics, "分析服务"),
    ]
    .into_iter()
    .map(|(svc, name)| {
        let endpoint = format!("http://{}:{DEFAULT_SCRAPE_PORT}/metrics", svc.as_str());
        ServiceMetricTarget {
            key: svc.as_str().to_owned(),
            name: name.to_owned(),
            port: DEFAULT_SCRAPE_PORT,
            endpoint: endpoint.clone(),
            endpoints: vec![endpoint],
        }
    })
    .collect()
}
fn validate_instance_label(instance: Option<&str>) -> Result<Option<&str>> {
    let Some(trimmed) = instance
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all" && *s != "*")
    else {
        return Ok(None);
    };
    if trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_' | b'[' | b']'))
    {
        return Err(AnalyticsError::Config(format!("非法节点实例参数: {trimmed}")));
    }
    Ok(Some(trimmed))
}
#[cfg(test)]
fn endpoint_filter(service: Option<&str>, targets: &[ServiceMetricTarget]) -> Result<String> {
    endpoint_filter_with_instance(service, None, targets)
}
fn endpoint_filter_with_instance(
    service: Option<&str>,
    instance: Option<&str>,
    targets: &[ServiceMetricTarget],
) -> Result<String> {
    let clean_inst = validate_instance_label(instance)?;
    match service.map(str::trim).filter(|s| !s.is_empty()) {
        Some("all") | None => Ok(match clean_inst {
            Some(inst) => format!(r#"{{instance="{inst}"}}"#),
            None => String::new(),
        }),
        Some(key) => {
            let target = targets
                .iter()
                .find(|t| t.key == key)
                .ok_or_else(|| AnalyticsError::Config(format!("Unsupported service: {key}")))?;
            Ok(match clean_inst {
                Some(inst) => format!(r#"{{service="{}",instance="{inst}"}}"#, target.key),
                None => format!(r#"{{service="{}"}}"#, target.key),
            })
        }
    }
}
/// vector `prometheus_scrape` 抓取间隔。
const SCRAPE_INTERVAL_SECS: u64 = 15;
/// 各服务指标端口（与 vector 抓取目标一致）。
const DEFAULT_SCRAPE_PORT: u16 = 9000;
/// 实时状态与服务健康的 `PromQL` rate 窗口（秒，4 × 抓取间隔）。
pub const REALTIME_LOOKBACK_SECS: u64 = 4 * SCRAPE_INTERVAL_SECS;
/// Overview 时间窗下限（秒）。
pub const OVERVIEW_MIN_SECS: u64 = 60;
/// Overview 时间窗上限（秒，31 天，与时序 / OLAP 查询上限一致）。
pub const OVERVIEW_MAX_SECS: u64 = 31 * 24 * 3600;

/// 服务级 QPS 排除的探活/指标路径与 404。
const PROBE_EXCLUSION: &str = r#"path!~"/health|/ready|/metrics",status!="404""#;

/// 步长自适应：范围/300 向上取整到 15s / 1m / 5m / 1h，超过 1h 取 1h 的整数倍。
#[must_use]
pub fn auto_step(range_secs: u64) -> u64 {
    let raw = range_secs.div_ceil(300).max(1);
    [15, 60, 300, 3_600]
        .into_iter()
        .find(|s| *s >= raw)
        .unwrap_or_else(|| raw.div_ceil(3_600) * 3_600)
}

/// rate 窗口：`max(step, 4 × 抓取间隔)`，保证每个窗口至少含 4 个样本且步长间无空洞。
#[must_use]
pub fn rate_window(step: u64) -> u64 {
    step.max(4 * SCRAPE_INTERVAL_SECS)
}

#[derive(Debug, Clone, Copy)]
enum ErrorClass {
    All,
    Client,
    Server,
}

fn business_qps_query(window: u64) -> String {
    format!("sum(rate(api_proxy_requests_total[{window}s]))")
}

/// 业务错误率；分母 `> 0` 过滤，无流量时无值（按 0 显示），不再被 `clamp_min` 压低。
fn business_error_rate_query(class: ErrorClass, window: u64) -> String {
    let selector = match class {
        ErrorClass::All => r#"result!="ok""#,
        ErrorClass::Client => r#"status=~"4..""#,
        ErrorClass::Server => r#"status=~"5..""#,
    };
    format!(
        "100 * sum(rate(api_proxy_requests_total{{{selector}}}[{window}s])) / (sum(rate(api_proxy_requests_total[{window}s])) > 0)"
    )
}

type RequestRateSummary = (
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);

fn summarize_request_rates(
    series: &[(BTreeMap<String, String>, f64)],
) -> RequestRateSummary {
    if series.is_empty() {
        return (None, None, None, None, None);
    }
    let mut total = 0.0;
    let mut ok = 0.0;
    let mut err = 0.0;
    let mut err_4xx = 0.0;
    let mut err_5xx = 0.0;
    for (labels, val) in series {
        if !val.is_finite() || *val < 0.0 {
            continue;
        }
        total += *val;
        if labels.get("result").map(String::as_str) == Some("ok") {
            ok += *val;
        } else {
            err += *val;
        }
        if let Some(status) = labels.get("status").map(String::as_str)
            && status.len() == 3
        {
            if status.starts_with('4') {
                err_4xx += *val;
            } else if status.starts_with('5') {
                err_5xx += *val;
            }
        }
    }
    if total <= 0.0 {
        return (Some(0.0), None, None, None, None);
    }
    (
        Some(total),
        Some(100.0 * ok / total),
        Some(100.0 * err / total),
        Some(100.0 * err_4xx / total),
        Some(100.0 * err_5xx / total),
    )
}

/// 标准 Prometheus `histogram_quantile` 线性桶插值（输入 `sum by (le) (rate(*_bucket[w]))`，返回秒）。
fn compute_histogram_quantile(
    quantile: f64,
    series: &[(BTreeMap<String, String>, f64)],
) -> Option<f64> {
    if !quantile.is_finite() || !(0.0..=1.0).contains(&quantile) {
        return None;
    }
    let mut buckets: Vec<(f64, f64)> = series
        .iter()
        .filter_map(|(labels, val)| {
            if !val.is_finite() || *val < 0.0 {
                return None;
            }
            let le_raw = labels.get("le")?.trim();
            let upper = if le_raw.eq_ignore_ascii_case("+inf") || le_raw.eq_ignore_ascii_case("inf")
            {
                f64::INFINITY
            } else {
                le_raw.parse::<f64>().ok()?
            };
            if upper.is_nan() {
                return None;
            }
            Some((upper, *val))
        })
        .collect();
    if buckets.len() < 2 {
        return None;
    }
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    buckets.dedup_by(|a, b| {
        if a.0.total_cmp(&b.0).is_eq() {
            b.1 += a.1;
            true
        } else {
            false
        }
    });
    if !buckets.last().is_some_and(|(u, _)| u.is_infinite()) || buckets.len() < 2 {
        return None;
    }
    for i in 1..buckets.len() {
        if buckets[i].1 < buckets[i - 1].1 {
            buckets[i].1 = buckets[i - 1].1;
        }
    }
    let observations = buckets.last()?.1;
    if !observations.is_finite() || observations <= 0.0 {
        return None;
    }
    let rank = quantile * observations;
    let b = buckets
        .iter()
        .position(|&(_, c)| c >= rank)
        .unwrap_or(buckets.len() - 1);
    if b == buckets.len() - 1 {
        return Some(buckets[buckets.len() - 2].0);
    }
    if b == 0 && buckets[0].0 <= 0.0 {
        return Some(buckets[0].0);
    }
    let bucket_start = if b > 0 { buckets[b - 1].0 } else { 0.0 };
    let bucket_end = buckets[b].0;
    let prev_count = if b > 0 { buckets[b - 1].1 } else { 0.0 };
    let count = buckets[b].1 - prev_count;
    if count <= 0.0 {
        return Some(bucket_end);
    }
    Some(bucket_start + (bucket_end - bucket_start) * ((rank - prev_count) / count))
}

fn business_latency_quantile_query(quantile: f64, window: u64) -> String {
    format!(
        "histogram_quantile({quantile}, sum(rate(api_proxy_duration_seconds_bucket[{window}s])) by (le))"
    )
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

#[cfg(test)]
fn build_metric_query(
    metric: &str,
    service: Option<&str>,
    targets: &[ServiceMetricTarget],
    window: u64,
    scope: &ContainerScope,
) -> Result<String> {
    build_metric_query_with_instance(metric, service, None, targets, window, scope)
}

fn build_metric_query_with_instance(
    metric: &str,
    service: Option<&str>,
    instance: Option<&str>,
    targets: &[ServiceMetricTarget],
    window: u64,
    scope: &ContainerScope,
) -> Result<String> {
    let filter = endpoint_filter_with_instance(service, instance, targets)?;
    let split_by_instance = instance
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s != "all");
    let group_by = if split_by_instance {
        "service, instance"
    } else {
        "service"
    };
    Ok(match metric {
        // 业务口径只来自网关代理请求，与 service 过滤无关。
        "qps" => business_qps_query(window),
        "error_rate" => business_error_rate_query(ErrorClass::All, window),
        "error_rate_4xx" => business_error_rate_query(ErrorClass::Client, window),
        "error_rate_5xx" => business_error_rate_query(ErrorClass::Server, window),
        "service_qps" => format!(
            "sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION}{}}}[{window}s]))",
            label_filter_suffix(&filter)
        ),
        "service_error_rate" => {
            let suffix = label_filter_suffix(&filter);
            format!(
                r#"100 * sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION},status=~"5.."{suffix}}}[{window}s])) / (sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION}{suffix}}}[{window}s])) > 0)"#
            )
        }
        "p50_latency_ms" | "p95_latency_ms" | "p99_latency_ms" => {
            let q = match metric {
                "p50_latency_ms" => 0.50,
                "p95_latency_ms" => 0.95,
                _ => 0.99,
            };
            if filter.is_empty() {
                business_latency_quantile_query(q, window)
            } else if split_by_instance {
                format!(
                    "histogram_quantile({q}, sum(rate(http_request_duration_seconds_bucket{filter}[{window}s])) by (le, instance))"
                )
            } else {
                format!(
                    "histogram_quantile({q}, sum(rate(http_request_duration_seconds_bucket{filter}[{window}s])) by (le))"
                )
            }
        }
        "active_connections" => format!("sum(active_connections{filter})"),
        // Gateway is the sole enforcement point; not multi-service.
        "ratelimit_rejections" => {
            format!(r#"sum(rate(gateway_ratelimit_decisions_total{{decision="deny"}}[{window}s]))"#)
        }
        "cert_min_expiry_days" => format!("min(cert_min_expiry_days{filter})"),
        "route_reload_lag_seconds" => "max(gateway_route_reload_lag_seconds)".to_string(),
        "ratelimit_snapshot_age_seconds" => {
            "max(gateway_ratelimit_snapshot_age_seconds)".to_string()
        }
        "process_cpu_cores" => {
            format!("sum by ({group_by}) (rate(process_cpu_seconds_total{filter}[{window}s]))")
        }
        "process_resident_memory_mb" => {
            format!("sum by ({group_by}) (process_resident_memory_bytes{filter}) / 1048576")
        }
        "process_open_fds" => format!("sum by ({group_by}) (process_open_fds{filter})"),
        "tokio_busy_ratio" => format!(
            "100 * sum by ({group_by}) (rate(tokio_worker_busy_seconds_total{filter}[{window}s])) / (sum by ({group_by}) (tokio_workers{filter}) > 0)"
        ),
        "tokio_alive_tasks" => format!("sum by ({group_by}) (tokio_alive_tasks{filter})"),
        "tokio_scheduler_lag_p99_ms" => format!(
            "histogram_quantile(0.99, sum by (le, {group_by}) (rate(tokio_scheduler_lag_seconds_bucket{filter}[{window}s]))) * 1000"
        ),
        "qps_by_mode" => {
            format!("sum by (mode) (rate(api_proxy_requests_total[{window}s]))")
        }
        "error_rate_by_mode" => format!(
            r#"100 * sum by (mode) (rate(api_proxy_requests_total{{result!="ok"}}[{window}s])) / (sum by (mode) (rate(api_proxy_requests_total[{window}s])) > 0)"#
        ),
        "p95_latency_ms_by_mode" => format!(
            "histogram_quantile(0.95, sum by (le, mode) (rate(api_proxy_duration_seconds_bucket[{window}s]))) * 1000"
        ),
        "gateway_platform_local_ms" => format!(
            "histogram_quantile(0.95, sum by (le, product_id) (rate(gateway_platform_local_seconds_bucket[{window}s]))) * 1000"
        ),
        other => {
            return upstream_billing_query(other, window)
                .or_else(|| flow_cache_query(other, window))
                .or_else(|| business_query(other, window))
                .or_else(|| assets_query(other, window))
                .or_else(|| infra_query(other, window, scope))
                .ok_or_else(|| AnalyticsError::Config(format!("Unsupported metric: {other}")));
        }
    })
}

/// 上游、熔断与计费链路指标（步骤 07 页面 3.2 / 6.1）。
fn upstream_billing_query(metric: &str, window: u64) -> Option<String> {
    Some(match metric {
        "breaker_state" => "max by (channel_code, name) (circuit_breaker_state)".to_string(),
        "cbpro_state" => "max(cbpro_current_state)".to_string(),
        "cbpro_transitions" => {
            format!("sum by (to_state) (increase(cbpro_state_transitions_total[{window}s]))")
        }
        "cbpro_protection_triggers" => {
            format!("sum by (trigger_type) (rate(cbpro_protection_triggers_total[{window}s]))")
        }
        "upstream_attempts" => {
            format!("sum by (mode, result) (rate(gateway_upstream_attempts_total[{window}s]))")
        }
        "upstream_wait_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, product_id) (rate(gateway_upstream_wait_seconds_bucket[{window}s]))) * 1000"
        ),
        "h2_streams_in_use" => "sum by (endpoint) (gateway_upstream_h2_streams_in_use)".to_string(),
        "h2_connects" => format!(
            "sum by (reason, result) (increase(gateway_upstream_h2_connects_total[{window}s]))"
        ),
        "h2_errors" => format!("sum by (kind) (rate(gateway_upstream_h2_errors_total[{window}s]))"),
        "h2_ready_wait_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, endpoint) (rate(gateway_upstream_h2_ready_wait_seconds_bucket[{window}s]))) * 1000"
        ),
        "bypass_upstream_qps" => {
            format!("sum by (method, result) (rate(bypass_upstream_requests_total[{window}s]))")
        }
        "billing_charge_batches" => {
            format!("sum by (result) (rate(billing_charge_batch_total[{window}s]))")
        }
        "billing_charge_items" => {
            format!("sum by (result) (rate(billing_charge_batch_items_total[{window}s]))")
        }
        "billing_outbox_pending" => "sum by (stage) (billing_outbox_pending)".to_string(),
        "billing_oldest_pending_age" => {
            "max by (stage) (billing_oldest_pending_age_seconds)".to_string()
        }
        "billing_charge_failures" => {
            format!("sum by (reason) (rate(billing_charge_failures_total[{window}s]))")
        }
        "billing_dead_letters" => "sum by (stage) (billing_dead_letters)".to_string(),
        "billing_charge_lag_p50_ms" | "billing_charge_lag_p99_ms" => {
            let q = if metric == "billing_charge_lag_p50_ms" {
                0.50
            } else {
                0.99
            };
            format!(
                "histogram_quantile({q}, sum by (le) (rate(billing_charge_lag_seconds_bucket[{window}s]))) * 1000"
            )
        }
        "billing_deductions" => {
            format!("sum by (result) (rate(billing_deductions_total[{window}s]))")
        }
        "balance_precheck" => {
            format!("sum by (source, result) (rate(gateway_balance_precheck_total[{window}s]))")
        }
        _ => return None,
    })
}
fn label_filter_suffix(filter: &str) -> String {
    filter
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .map_or_default(|value| format!(",{value}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_test_scope() -> ContainerScope {
        ContainerScope::from_config(&crate::config::GreptimeDBConfig::default())
    }

    fn build_metric_query(
        metric: &str,
        service: Option<&str>,
        targets: &[ServiceMetricTarget],
        window: u64,
    ) -> Result<String> {
        super::build_metric_query(metric, service, targets, window, &default_test_scope())
    }

    #[test]
    fn filter_uses_service_label() -> Result<()> {
        let t = default_service_targets();
        assert_eq!(
            endpoint_filter(Some("mazbri-auth"), &t)?,
            r#"{service="mazbri-auth"}"#
        );
        assert_eq!(endpoint_filter(Some("all"), &t)?, "");
        assert_eq!(endpoint_filter(None, &t)?, "");
        Ok(())
    }

    #[test]
    fn filter_rejects_unknown_and_legacy() {
        let t = default_service_targets();
        assert!(endpoint_filter(Some("auth"), &t).is_err());
        assert!(endpoint_filter(Some("mazbri-mgmt-api"), &t).is_err());
    }

    #[test]
    fn defaults_cover_all_canonical() {
        let keys: Vec<_> = default_service_targets()
            .into_iter()
            .map(|t| t.key)
            .collect();
        for s in mazbri_core::CANONICAL_SERVICES {
            assert!(keys.contains(&s.as_str().to_owned()));
        }
    }

    #[test]
    fn error_rate_query_contains_service_label() -> Result<()> {
        let q = build_metric_query(
            "p95_latency_ms",
            Some("mazbri-gateway"),
            &default_service_targets(),
            60,
        )?;
        assert!(q.contains(r#"service="mazbri-gateway""#));
        assert!(q.contains("[60s]"));
        Ok(())
    }

    #[test]
    fn auto_step_rounds_up_to_fixed_grid() {
        assert_eq!(auto_step(900), 15);
        assert_eq!(auto_step(3_600), 15);
        assert_eq!(auto_step(4_501), 60);
        assert_eq!(auto_step(6 * 3_600), 300);
        assert_eq!(auto_step(24 * 3_600), 300);
        assert_eq!(auto_step(7 * 86_400), 3_600);
        assert_eq!(auto_step(30 * 86_400), 3 * 3_600);
    }

    #[test]
    fn rate_window_covers_at_least_four_scrapes() {
        assert_eq!(rate_window(15), 60);
        assert_eq!(rate_window(60), 60);
        assert_eq!(rate_window(3_600), 3_600);
        let q = build_metric_query("qps", None, &default_service_targets(), rate_window(3_600))
            .expect("qps");
        assert_eq!(q, "sum(rate(api_proxy_requests_total[3600s]))");
    }

    #[test]
    fn error_rate_has_no_clamp_and_splits_classes() -> Result<()> {
        let t = default_service_targets();
        let all = build_metric_query("error_rate", None, &t, 60)?;
        assert!(!all.contains("clamp_min"));
        assert!(all.contains(r#"result!="ok""#) && all.contains("> 0)"));
        assert!(build_metric_query("error_rate_4xx", None, &t, 60)?.contains(r#"status=~"4..""#));
        assert!(build_metric_query("error_rate_5xx", None, &t, 60)?.contains(r#"status=~"5..""#));
        Ok(())
    }

    #[test]
    fn service_qps_excludes_probes_and_splits_by_service() -> Result<()> {
        let q = build_metric_query(
            "service_qps",
            Some("mazbri-mgmt"),
            &default_service_targets(),
            60,
        )?;
        assert!(q.starts_with("sum by (service)"));
        assert!(q.contains(r#"path!~"/health|/ready|/metrics""#));
        assert!(q.contains(r#"status!="404""#));
        assert!(q.contains(r#"service="mazbri-mgmt""#));
        Ok(())
    }

    #[test]
    fn business_latency_uses_api_proxy_without_service_filter() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("p95_latency_ms", None, &t, 60)?;
        assert!(q.contains("api_proxy_duration_seconds_bucket"));
        assert!(!q.contains("http_request_duration_seconds_bucket"));
        let scoped = build_metric_query("p95_latency_ms", Some("mazbri-gateway"), &t, 60)?;
        assert!(scoped.contains("http_request_duration_seconds_bucket"));
        Ok(())
    }

    #[test]
    fn upstream_billing_metrics_split_by_labels() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("breaker_state", None, &t, 60)?;
        assert_eq!(q, "max by (channel_code, name) (circuit_breaker_state)");
        let q = build_metric_query("upstream_attempts", None, &t, 60)?;
        assert!(q.contains("by (mode, result)") && q.contains("[60s]"));
        assert!(build_metric_query("no_such_metric", None, &t, 60).is_err());
        Ok(())
    }

    #[test]
    fn timeseries_step_guardrail_enforces_positive_and_1500_points() {
        assert_eq!(resolve_timeseries_step(0, 1_500, Some(1)), Ok(1));
        assert!(resolve_timeseries_step(0, 1_501, Some(1)).is_err());
        assert!(resolve_timeseries_step(0, 86_400, Some(1)).is_err());
        assert!(resolve_timeseries_step(0, 300, Some(0)).is_err());
        assert!(resolve_timeseries_step(0, 300, Some(-10)).is_err());
        assert!(resolve_timeseries_step(300, 300, Some(15)).is_err());
        assert_eq!(resolve_timeseries_step(0, 3_600, None), Ok(15));
    }

    #[test]
    fn business_metrics_use_bounded_labels() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("auth_failures", None, &t, 60)?;
        assert_eq!(q, "sum by (reason) (rate(auth_failures_total[60s]))");
        let q = build_metric_query("gateway_upstream_timeouts", None, &t, 60)?;
        assert!(q.contains("by (mode, phase)"));
        let q = build_metric_query("billing_charge_lag_p99_ms", None, &t, 60)?;
        assert!(q.contains("billing_charge_lag_seconds_bucket"));
        let q = build_metric_query("pipeline_freshness_seconds", None, &t, 60)?;
        assert!(q.contains("by (store, table)"));
        Ok(())
    }

    #[test]
    fn filesystem_query_filters_virtual_mounts() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("host_filesystem_usage_ratio", None, &t, 60)?;
        assert!(q.contains(r#"filesystem=~"ext4|xfs|overlay""#), "{q}");
        assert!(
            q.contains(r#"mountpoint!~"/etc/(hosts|hostname|resolv\\.conf)|/(proc|sys|dev|run)($|/.*)""#),
            "{q}"
        );
        let catalog = metric_catalog();
        for key in ["pg_up", "redis_up"] {
            let item = catalog.iter().find(|m| m.key == key).expect(key);
            assert_eq!(item.unit, "", "{key} must not expose raw bool unit");
        }
        Ok(())
    }

    #[test]
    fn infra_metrics_build_and_cover_catalog() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("host_filesystem_usage_ratio", None, &t, 60)?;
        assert!(q.contains("host_filesystem_used_ratio"));
        assert!(q.contains(r#"filesystem=~"ext4|xfs|overlay""#));
        let q = build_metric_query("container_cpu_cores", None, &t, 60)?;
        assert!(q.contains("container_cpu_usage_seconds_total"), "{q}");
        assert!(q.contains(r#"id=~"/docker/.+|/system\\.slice/docker-.+",name!="""#), "{q}");
        assert!(q.contains("container_label_io_kubernetes_container_name!="), "{q}");
        assert!(q.contains("container_label_com_docker_compose_service"), "{q}");
        assert!(q.contains("container_label_io_kubernetes_pod_name"), "{q}");
        // Greptime: rate(a[w]) or rate(b[w])，禁止 rate(a or b)
        assert!(q.contains("rate(container_cpu_usage_seconds_total{"), "{q}");
        assert!(q.contains(") or rate(container_cpu_usage_seconds_total{"), "{q}");
        assert!(!q.contains("} or container_cpu_usage_seconds_total{"), "{q}");
        let q_rx = build_metric_query("container_network_rx_bytes", None, &t, 60)?;
        assert!(q_rx.contains(") or rate(container_network_receive_bytes_total{"), "{q_rx}");
        let q_rst = build_metric_query("container_restarts", None, &t, 60)?;
        assert!(q_rst.contains("changes(container_start_time_seconds{"), "{q_rst}");
        assert!(q_rst.contains(") or changes(container_start_time_seconds{"), "{q_rst}");
        let q_oom = build_metric_query("container_oom_events", None, &t, 60)?;
        assert!(q_oom.contains("increase(container_oom_events_total{"), "{q_oom}");
        assert!(q_oom.contains(") or increase(container_oom_events_total{"), "{q_oom}");
        // 默认按服务/pod 聚合，不含 id；明细 BY 保留 id 供排障钻取
        assert!(!q.contains(", id)"), "{q}");
        let detail = container_group_by(true);
        assert!(
            detail.contains(", id")
                && detail.contains("container_label_com_docker_compose_service")
                && detail.contains("container_label_io_kubernetes_pod_name"),
            "{detail}"
        );
        assert_eq!(container_group_by(false), CONTAINER_BY);
        let q = build_metric_query("vector_buffer_usage_ratio", None, &t, 60)?;
        assert!(q.contains("vector_buffer_size_bytes"));
        let q = build_metric_query("pg_cache_hit_ratio", None, &t, 60)?;
        assert!(q.contains("pg_stat_database_blks_hit"));
        for &(key, _, _, _) in INFRA_CATALOG {
            build_metric_query(key, None, &t, 60)?;
        }
        Ok(())
    }

    #[test]
    fn container_scope_filters_compose_project_and_k8s_namespace() -> Result<()> {
        let t = default_service_targets();
        let default_q = build_metric_query("container_cpu_cores", None, &t, 60)?;
        assert!(
            default_q.contains(r#"container_label_com_docker_compose_project="mazbri""#),
            "{default_q}"
        );
        assert!(
            !default_q.contains("container_label_io_kubernetes_pod_namespace="),
            "{default_q}"
        );

        let k8s_cfg = crate::config::GreptimeDBConfig {
            http_url: "http://logs.greptimedb.local:4000".into(),
            container_compose_project: "  ".into(),
            container_k8s_namespace: Some("mazbri-prod".into()),
            ..crate::config::GreptimeDBConfig::default()
        };
        assert!(k8s_cfg.validate().is_ok());
        let k8s_scope = ContainerScope::from_config(&k8s_cfg);
        assert_eq!(k8s_scope.compose_project, None);
        assert_eq!(k8s_scope.k8s_namespace.as_deref(), Some("mazbri-prod"));
        let k8s_q = super::build_metric_query("container_memory_mb", None, &t, 60, &k8s_scope)?;
        assert!(
            !k8s_q.contains("container_label_com_docker_compose_project="),
            "{k8s_q}"
        );
        assert!(
            k8s_q.contains(r#"container_label_io_kubernetes_pod_namespace="mazbri-prod""#),
            "{k8s_q}"
        );

        let bad_cfg = crate::config::GreptimeDBConfig {
            http_url: "http://logs.greptimedb.local:4000".into(),
            container_compose_project: r#"mazbri""#.into(),
            ..crate::config::GreptimeDBConfig::default()
        };
        assert!(bad_cfg.validate().is_err());
        Ok(())
    }

    #[test]
    fn assets_query_builds_cert_and_route_metrics() {
        let q = assets_query("cert_issuance", 60).expect("q");
        assert!(q.contains("cert_issuance_total"), "{q}");
        let q = assets_query("route_reload_total", 60).expect("q");
        assert!(q.contains("gateway_route_reload_total"), "{q}");
        let q = assets_query("build_info", 60).expect("q");
        assert!(q.contains("mazbri_build_info"), "{q}");
        assert!(assets_query("nope", 60).is_none());
    }

    #[test]
    fn flow_cache_query_builds_ratelimit_and_cache() {
        let q = flow_cache_query("ratelimit_decisions", 60).expect("q");
        assert!(q.contains("gateway_ratelimit_decisions_total"));
        assert!(q.contains("decision"));
        let q = flow_cache_query("cache_hit_ratio", 60).expect("q");
        let q2 = flow_cache_query("gateway_quota_usage_ratio", 60).expect("quota");
        assert!(q2.contains("gateway_quota_usage_ratio"));
        assert!(q.contains("cache_operations_total"));
        for &(key, _, _, _) in FLOW_CACHE_CATALOG {
            assert!(
                flow_cache_query(key, 60).is_some(),
                "missing query for {key}"
            );
        }
    }

    #[test]
    fn runtime_metrics_filter_by_service() -> Result<()> {
        let t = default_service_targets();
        for &(key, ..) in SERVICE_RUNTIME_CATALOG {
            let q = build_metric_query(key, Some("mazbri-auth"), &t, 60)?;
            assert!(q.contains(r#"{service="mazbri-auth"}"#), "{key}: {q}");
            assert!(q.contains("by (") && q.contains("service"), "{key}: {q}");
        }
        Ok(())
    }

    #[test]
    fn build_versions_join_sha_and_pick_highest() {
        let row = |svc: &str, ver: &str, sha: &str| {
            (
                BTreeMap::from([
                    ("service".to_owned(), svc.to_owned()),
                    ("version".to_owned(), ver.to_owned()),
                    ("git_sha".to_owned(), sha.to_owned()),
                ]),
                1.0,
            )
        };
        let v = build_versions(vec![
            row("mazbri-auth", "0.2.9", "aaa"),
            row("mazbri-auth", "0.2.10", "bbb"),
            row("mazbri-cache", "0.2.10", ""),
        ]);
        assert_eq!(
            v.get("mazbri-auth").map(String::as_str),
            Some("0.2.10 (bbb)")
        );
        assert_eq!(v.get("mazbri-cache").map(String::as_str), Some("0.2.10"));
    }

    #[test]
    fn epoch_secs_rejects_non_finite() {
        assert_eq!(epoch_secs(1_761_900_000.7), Some(1_761_900_000));
        assert_eq!(epoch_secs(f64::NAN), None);
        assert_eq!(epoch_secs(0.0), None);
    }

    #[test]
    fn targets_carry_port_and_endpoint() -> Result<()> {
        let t = default_service_targets();
        assert!(
            t.iter()
                .all(|x| x.port == 9000 && x.endpoint.ends_with(":9000/metrics"))
        );
        let custom = ServiceMetricTarget::new(
            "mazbri-auth".into(),
            "认证".into(),
            "https://auth.example/metrics".into(),
        )?;
        assert_eq!(custom.port, 443);
        assert!(ServiceMetricTarget::new("x".into(), "x".into(), "auth:9000".into()).is_err());
        Ok(())
    }

    #[test]
    fn range_result_keeps_every_series_with_labels() -> std::result::Result<(), serde_json::Error> {
        let data: PrometheusData = serde_json::from_value(serde_json::json!({
            "result": [
                {"metric": {"service": "mazbri-gateway"}, "values": [[1, "0.5"], [2, "NaN"]]},
                {"metric": {"service": "mazbri-auth"}, "values": [[1, "0.25"]]}
            ]
        }))?;
        let series: Vec<_> = data.result.into_iter().map(range_series).collect();
        assert_eq!(series.len(), 2);
        assert_eq!(
            series[0].labels.get("service").map(String::as_str),
            Some("mazbri-gateway")
        );
        assert_eq!(series[0].points.len(), 1);
        assert_eq!(series[1].points[0].timestamp, 1);
        Ok(())
    }

    #[test]
    fn realtime_lookback_covers_four_scrapes() {
        assert_eq!(super::REALTIME_LOOKBACK_SECS, 60);
        assert_eq!(super::REALTIME_LOOKBACK_SECS, 4 * super::SCRAPE_INTERVAL_SECS);
    }

    #[test]
    fn overview_window_rejects_out_of_range_without_clamp() {
        assert!(super::overview_window(100, 100).is_err());
        assert!(super::overview_window(0, 59).is_err());
        let max = i64::try_from(super::OVERVIEW_MAX_SECS).expect("fits");
        assert!(super::overview_window(0, max + 1).is_err());
        let w = super::overview_window(0, 30 * 86_400).expect("30d 合法");
        assert_eq!(w.lookback_secs, 30 * 86_400, "30d 不再被截成 7d");
        assert_eq!((w.start, w.end), (0, 30 * 86_400));
    }

    fn raw(sample: Option<f64>, err: Option<f64>) -> super::RawTraffic {
        super::RawTraffic {
            qps: Some(1.0),
            success_rate: Some(100.0),
            error_rate: err,
            error_rate_4xx: None,
            error_rate_5xx: None,
            p50: Some(0.01),
            p95: None,
            p99: Some(0.2),
            sample_raw: sample,
            rate_limit_rejections_per_sec: f64::NAN,
        }
    }

    #[test]
    fn traffic_with_samples_reports_zero_errors_not_null() {
        let t = super::gate_traffic(&raw(Some(509.0), None));
        assert_eq!(t.sample_count, 509);
        assert_eq!(t.error_rate, Some(0.0));
        assert_eq!(t.error_rate_4xx, Some(0.0));
        assert_eq!(t.error_rate_5xx, Some(0.0));
        assert_eq!(t.p99_latency_ms, Some(200.0));
        assert_eq!(t.p95_latency_ms, None, "延迟缺序列仍为 null");
        assert!(t.rate_limit_rejections_per_sec.abs() < f64::EPSILON);
    }

    #[test]
    fn traffic_without_samples_is_all_null() {
        let t = super::gate_traffic(&raw(Some(0.0), Some(3.0)));
        assert_eq!(t.sample_count, 0);
        assert!(t.qps.is_none() && t.success_rate.is_none() && t.error_rate.is_none());
        assert!(t.error_rate_4xx.is_none() && t.p99_latency_ms.is_none());
    }

    #[test]
    fn endpoint_filter_treats_blank_service_as_unfiltered() -> Result<()> {
        let targets = default_service_targets();
        assert_eq!(super::endpoint_filter(None, &targets)?, "");
        assert_eq!(super::endpoint_filter(Some(""), &targets)?, "");
        assert_eq!(super::endpoint_filter(Some("   "), &targets)?, "");
        assert_eq!(super::endpoint_filter(Some("all"), &targets)?, "");
        assert_eq!(
            super::endpoint_filter(Some("mazbri-gateway"), &targets)?,
            r#"{service="mazbri-gateway"}"#
        );
        assert_eq!(
            super::endpoint_filter_with_instance(
                Some("mazbri-gateway"),
                Some("192.168.50.51:9000"),
                &targets
            )?,
            r#"{service="mazbri-gateway",instance="192.168.50.51:9000"}"#
        );
        assert!(super::endpoint_filter_with_instance(
            Some("mazbri-gateway"),
            Some(r#"bad"inst"#),
            &targets
        )
        .is_err());

        // Multi-node snapshot assembly test (2 healthy + 1 unhealthy => under_replicated)
        let multi_target = ServiceMetricTarget::with_endpoints(
            "mazbri-cbpro".into(),
            "熔断保护服务".into(),
            vec![
                "http://10.0.0.11:9000/metrics".into(),
                "http://10.0.0.12:9000/metrics".into(),
                "http://10.0.0.13:9000/metrics".into(),
            ],
        )?;
        let mk = |inst: &str, v: f64| {
            (
                BTreeMap::from([
                    ("service".to_owned(), "mazbri-cbpro".to_owned()),
                    ("instance".to_owned(), inst.to_owned()),
                ]),
                v,
            )
        };
        let snaps = super::assemble_app_runtime_snapshots(
            &[multi_target],
            &super::AppVectorInputs {
                health: vec![
                    mk("10.0.0.11:9000", 1.0),
                    mk("10.0.0.12:9000", 1.0),
                    mk("10.0.0.13:9000", 0.0),
                ],
                ready: vec![
                    mk("10.0.0.11:9000", 1.0),
                    mk("10.0.0.12:9000", 1.0),
                    mk("10.0.0.13:9000", 0.0),
                ],
                config: Vec::new(),
                active: Vec::new(),
                idle: Vec::new(),
                panics: Vec::new(),
                busy: Vec::new(),
                started: Vec::new(),
                cpu: vec![mk("10.0.0.11:9000", 0.4), mk("10.0.0.12:9000", 0.6)],
                memory: Vec::new(),
                fds: Vec::new(),
                build: Vec::new(),
            },
        );
        let cb = snaps.get("mazbri-cbpro").expect("mazbri-cbpro");
        assert_eq!(cb.total_instances, 3);
        assert_eq!(cb.healthy_instances, 2);
        assert!(cb.under_replicated);
        assert_eq!(cb.instances[0].node_ip.as_deref(), Some("10.0.0.11"));
        assert_eq!(cb.instances[2].status, ComponentStatus::Red);
        Ok(())
    }

    #[test]
    fn merged_traffic_rates_and_histogram_quantiles_match_prometheus() {
        let rate_series = vec![
            (
                BTreeMap::from([
                    ("result".to_owned(), "ok".to_owned()),
                    ("status".to_owned(), "200".to_owned()),
                ]),
                80.0,
            ),
            (
                BTreeMap::from([
                    ("result".to_owned(), "client_error".to_owned()),
                    ("status".to_owned(), "429".to_owned()),
                ]),
                15.0,
            ),
            (
                BTreeMap::from([
                    ("result".to_owned(), "upstream_error".to_owned()),
                    ("status".to_owned(), "502".to_owned()),
                ]),
                5.0,
            ),
        ];
        let (qps, ok, err, e4, e5) = super::summarize_request_rates(&rate_series);
        assert_eq!(qps, Some(100.0));
        assert_eq!(ok, Some(80.0));
        assert_eq!(err, Some(20.0));
        assert_eq!(e4, Some(15.0));
        assert_eq!(e5, Some(5.0));

        let buckets = vec![
            (BTreeMap::from([("le".to_owned(), "0.01".to_owned())]), 50.0),
            (BTreeMap::from([("le".to_owned(), "0.1".to_owned())]), 95.0),
            (BTreeMap::from([("le".to_owned(), "1.0".to_owned())]), 99.0),
            (BTreeMap::from([("le".to_owned(), "+Inf".to_owned())]), 100.0),
        ];
        let p50 = super::compute_histogram_quantile(0.50, &buckets).expect("p50");
        let p95 = super::compute_histogram_quantile(0.95, &buckets).expect("p95");
        let p99 = super::compute_histogram_quantile(0.99, &buckets).expect("p99");
        let p999 = super::compute_histogram_quantile(0.999, &buckets).expect("p999");
        assert!((p50 - 0.01).abs() < 1e-9);
        assert!((p95 - 0.1).abs() < 1e-9);
        assert!((p99 - 1.0).abs() < 1e-9);
        assert!((p999 - 1.0).abs() < 1e-9, "+Inf 桶回退最高有限上界");
        assert!(super::compute_histogram_quantile(0.50, &[]).is_none());
    }
}
