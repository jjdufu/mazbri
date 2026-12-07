mod gateway;
mod infra;
mod slo;
mod vector;

pub(crate) use infra::{
    CONTAINER_BY, ContainerScope, container_changes_or, container_or, container_rate_or,
};

use crate::error::{AnalyticsError, Result};
use crate::greptimedb::components::{
    ComponentGroup, ComponentHealth, ComponentReason, ComponentStatus,
};
use gateway::{
    metric_catalog_assets, metric_catalog_business, metric_catalog_core, metric_catalog_flow_cache,
    metric_catalog_traffic, metric_catalog_upstream_billing,
};
use infra::metric_catalog_infra;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use vector::metric_catalog_service_runtime;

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

fn overview_window(start: i64, end: i64) -> Result<OverviewWindow> {
    let span = u64::try_from(end.saturating_sub(start)).unwrap_or(0);
    if !(OVERVIEW_MIN_SECS..=OVERVIEW_MAX_SECS).contains(&span) {
        return Err(AnalyticsError::Config(format!(
            "时间窗须在 {OVERVIEW_MIN_SECS}s 到 {OVERVIEW_MAX_SECS}s 之间"
        )));
    }
    Ok(OverviewWindow {
        start,
        end,
        lookback_secs: span,
    })
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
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
        || !trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_' | b'[' | b']')
        })
    {
        return Err(AnalyticsError::Config(format!(
            "非法节点实例参数: {trimmed}"
        )));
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

#[cfg(test)]
use gateway::{
    FLOW_CACHE_CATALOG, RawTraffic, assets_query, build_metric_query, compute_histogram_quantile,
    flow_cache_query, gate_traffic, summarize_request_rates,
};
#[cfg(test)]
use infra::{INFRA_CATALOG, container_group_by};
#[cfg(test)]
use slo::pick_worst_error_budget;
#[cfg(test)]
use vector::{
    AppVectorInputs, SERVICE_RUNTIME_CATALOG, assemble_app_runtime_snapshots, build_versions,
    epoch_secs, range_series,
};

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
    fn metric_catalog_has_no_duplicate_keys() {
        let mut seen = std::collections::HashSet::new();
        for item in metric_catalog() {
            assert!(
                seen.insert(item.key),
                "duplicate metric catalog key: {}",
                item.key
            );
        }
    }

    #[test]
    fn protocol_native_red_routes_bypass_auth_and_cache() -> Result<()> {
        let t = default_service_targets();
        let bp_qps = build_metric_query("service_qps", Some("mazbri-bypass"), &t, 60)?;
        assert!(bp_qps.contains("bypass_upstream_requests_total"));
        assert!(bp_qps.contains(r#"service="mazbri-bypass""#));
        let bp_err = build_metric_query("service_error_rate", Some("mazbri-bypass"), &t, 60)?;
        assert!(bp_err.contains(r#"result!="ok""#));
        assert!(bp_err.contains("or (0 *"));
        let bp_lat = build_metric_query("p95_latency_ms", Some("mazbri-bypass"), &t, 60)?;
        assert!(bp_lat.contains("bypass_upstream_duration_seconds_bucket"));

        let auth_qps = build_metric_query("service_qps", Some("mazbri-auth"), &t, 60)?;
        assert!(auth_qps.contains("auth_key_validation_total"));
        let auth_err = build_metric_query("service_error_rate", Some("mazbri-auth"), &t, 60)?;
        assert!(auth_err.contains(r#"result!="valid""#));
        let auth_lat = build_metric_query("p95_latency_ms", Some("mazbri-auth"), &t, 60)?;
        assert!(auth_lat.contains("auth_validation_duration_seconds_bucket"));

        let cache_qps = build_metric_query("service_qps", Some("mazbri-cache"), &t, 60)?;
        assert!(cache_qps.contains("cache_operations_total"));
        let cache_lat = build_metric_query("p95_latency_ms", Some("mazbri-cache"), &t, 60)?;
        assert!(cache_lat.contains("cache_operation_duration_seconds_bucket"));

        let gw_err = build_metric_query("service_error_rate", Some("mazbri-gateway"), &t, 60)?;
        assert!(gw_err.contains("or (0 *"), "{gw_err}");
        Ok(())
    }

    #[test]
    fn specific_service_metrics_apply_service_and_instance_filter() -> Result<()> {
        let t = default_service_targets();
        let q = super::gateway::build_metric_query_with_instance(
            "auth_key_validation",
            Some("mazbri-auth"),
            Some("mazbri-auth:9000"),
            &t,
            60,
            &ContainerScope::default(),
        )?;
        assert!(q.contains(r#"service="mazbri-auth""#), "{q}");
        assert!(q.contains(r#"instance="mazbri-auth:9000""#), "{q}");
        Ok(())
    }

    #[test]
    fn filesystem_query_filters_virtual_mounts() -> Result<()> {
        let t = default_service_targets();
        let q = build_metric_query("host_filesystem_usage_ratio", None, &t, 60)?;
        assert!(q.contains(r#"filesystem=~"ext4|xfs|overlay""#), "{q}");
        assert!(
            q.contains(
                r#"mountpoint!~"/etc/(hosts|hostname|resolv\\.conf)|/(proc|sys|dev|run)($|/.*)""#
            ),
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
        assert!(
            q.contains(r#"id=~"/docker/.+|/system\\.slice/docker-.+",name!="""#),
            "{q}"
        );
        assert!(
            q.contains("container_label_io_kubernetes_container_name!="),
            "{q}"
        );
        assert!(
            q.contains("container_label_com_docker_compose_service"),
            "{q}"
        );
        assert!(q.contains("container_label_io_kubernetes_pod_name"), "{q}");
        // Greptime: rate(a[w]) or rate(b[w])，禁止 rate(a or b)
        assert!(q.contains("rate(container_cpu_usage_seconds_total{"), "{q}");
        assert!(
            q.contains(") or rate(container_cpu_usage_seconds_total{"),
            "{q}"
        );
        assert!(
            !q.contains("} or container_cpu_usage_seconds_total{"),
            "{q}"
        );
        let q_rx = build_metric_query("container_network_rx_bytes", None, &t, 60)?;
        assert!(
            q_rx.contains(") or rate(container_network_receive_bytes_total{"),
            "{q_rx}"
        );
        let q_rst = build_metric_query("container_restarts", None, &t, 60)?;
        assert!(
            q_rst.contains("changes(container_start_time_seconds{"),
            "{q_rst}"
        );
        assert!(
            q_rst.contains(") or changes(container_start_time_seconds{"),
            "{q_rst}"
        );
        let q_oom = build_metric_query("container_oom_events", None, &t, 60)?;
        assert!(
            q_oom.contains("increase(container_oom_events_total{"),
            "{q_oom}"
        );
        assert!(
            q_oom.contains(") or increase(container_oom_events_total{"),
            "{q_oom}"
        );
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
        assert_eq!(
            super::REALTIME_LOOKBACK_SECS,
            4 * super::SCRAPE_INTERVAL_SECS
        );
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
        assert!(
            super::endpoint_filter_with_instance(
                Some("mazbri-gateway"),
                Some(r#"bad"inst"#),
                &targets
            )
            .is_err()
        );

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
            (
                BTreeMap::from([("le".to_owned(), "+Inf".to_owned())]),
                100.0,
            ),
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

    #[test]
    fn pick_worst_error_budget_selects_minimum_finite_remaining() {
        let series = vec![
            (
                BTreeMap::from([("slo".to_owned(), "healthy".to_owned())]),
                0.95,
            ),
            (
                BTreeMap::from([("slo".to_owned(), "nan_slo".to_owned())]),
                f64::NAN,
            ),
            (
                BTreeMap::from([("slo".to_owned(), "exhausted".to_owned())]),
                -0.25,
            ),
            (
                BTreeMap::from([("slo".to_owned(), "warning".to_owned())]),
                0.12,
            ),
        ];
        let (name, rem) = super::pick_worst_error_budget(series);
        assert_eq!(name.as_deref(), Some("exhausted"));
        assert_eq!(rem, Some(-0.25));
        assert_eq!(super::pick_worst_error_budget(Vec::new()), (None, None));
    }
}
