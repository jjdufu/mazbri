use super::infra::{ContainerScope, infra_query};
use super::vector::finite_or_zero;
use super::{
    BillingPipelineOverview, MetricCatalogItem, PROBE_EXCLUSION, REALTIME_LOOKBACK_SECS,
    ServiceMetricTarget, TrafficKpis, endpoint_filter_with_instance,
};
use crate::error::{AnalyticsError, Result};
use crate::greptimedb::client::GreptimeDBClient;
use std::collections::BTreeMap;

impl GreptimeDBClient {
    pub(super) async fn fetch_traffic(&self, w: u64, eval_at: Option<i64>) -> Result<RawTraffic> {
        let rates_q = format!("sum by (result, status) (rate(api_proxy_requests_total[{w}s]))");
        let buckets_q = format!("sum by (le) (rate(api_proxy_duration_seconds_bucket[{w}s]))");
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
    pub(super) async fn fetch_realtime_gauges(
        &self,
    ) -> Result<(BillingPipelineOverview, f64, f64, f64, Option<f64>)> {
        tokio::try_join!(
            self.query_billing_pipeline_overview(REALTIME_LOOKBACK_SECS),
            self.prometheus_instant_value_at("sum(active_connections)", None),
            self.prometheus_instant_value_at("sum(active_proxy_connections)", None),
            self.prometheus_instant_value_at(
                "count(max by (channel_code, name) (circuit_breaker_state) == 2)",
                None
            ),
            self.prometheus_instant_value_opt_at("min(cert_min_expiry_days)", None),
        )
    }

    pub(super) async fn query_billing_pipeline_overview(
        &self,
        w: u64,
    ) -> Result<BillingPipelineOverview> {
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
}

fn sample_count_from_increase(raw: Option<f64>) -> u64 {
    raw.filter(|v| v.is_finite() && *v > 0.0)
        .map_or(0, |v| mazbri_core::num::f64_to_u64(v.round().max(0.0)))
}

/// 流量 KPI 原始读数（未按样本数门控）。
pub(super) struct RawTraffic {
    pub(super) qps: Option<f64>,
    pub(super) success_rate: Option<f64>,
    pub(super) error_rate: Option<f64>,
    pub(super) error_rate_4xx: Option<f64>,
    pub(super) error_rate_5xx: Option<f64>,
    pub(super) p50: Option<f64>,
    pub(super) p95: Option<f64>,
    pub(super) p99: Option<f64>,
    pub(super) sample_raw: Option<f64>,
    pub(super) rate_limit_rejections_per_sec: f64,
}

/// 无样本时率/延迟一律 `None`（禁止 0% 冒充）；有样本时错误率缺序列 = 没有错误 = 0。
pub(super) fn gate_traffic(raw: &RawTraffic) -> TrafficKpis {
    let sample_count = sample_count_from_increase(raw.sample_raw);
    let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
    let has = sample_count > 0;
    let rate = |v: Option<f64>| if has { finite(v) } else { None };
    let error = |v: Option<f64>| {
        if has {
            Some(finite(v).unwrap_or(0.0))
        } else {
            None
        }
    };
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

pub(super) fn metric_catalog_core() -> Vec<MetricCatalogItem> {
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

/// 步骤 20：限流 / 缓存页面指标目录。
pub(super) const FLOW_CACHE_CATALOG: &[(&str, &str, &str, &str)] = &[
    (
        "ratelimit_decisions",
        "限流决策速率（按 decision/reason/source/degraded）",
        "ops/s",
        "line",
    ),
    (
        "ratelimit_channel_decisions",
        "渠道限流决策速率",
        "ops/s",
        "line",
    ),
    (
        "ratelimit_snapshot_refresh",
        "限流快照刷新速率",
        "ops/s",
        "line",
    ),
    (
        "ratelimit_usage_flush",
        "限流用量 flush 速率",
        "ops/s",
        "line",
    ),
    (
        "gateway_quota_usage_ratio",
        "配额使用率（网关本地桶，无 tenant 标签）",
        "ratio",
        "line",
    ),
    ("cache_hit_ratio", "缓存命中率 hit/(hit+miss)", "%", "line"),
    (
        "cache_operations",
        "缓存操作速率（按 operation/result）",
        "ops/s",
        "line",
    ),
    ("cache_operation_p95_ms", "缓存操作 P95 时延", "ms", "line"),
    ("gateway_crypto_cache", "网关 crypto 缓存", "ops/s", "line"),
    ("bypass_config_cache", "bypass 配置缓存", "ops/s", "line"),
];

pub(super) fn metric_catalog_flow_cache() -> Vec<MetricCatalogItem> {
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

#[cfg(test)]
pub(super) fn flow_cache_query(metric: &str, window: u64) -> Option<String> {
    flow_cache_query_with_filter(metric, window, "")
}

pub(super) fn flow_cache_query_with_filter(
    metric: &str,
    window: u64,
    filter: &str,
) -> Option<String> {
    let suffix = label_filter_suffix(filter);
    Some(match metric {
        "ratelimit_decisions" => format!(
            "sum by (decision, reason, source, degraded) (rate(gateway_ratelimit_decisions_total{filter}[{window}s]))"
        ),
        "ratelimit_channel_decisions" => format!(
            "sum by (decision, reason) (rate(gateway_channel_ratelimit_decisions_total{filter}[{window}s]))"
        ),
        "ratelimit_snapshot_age_seconds" => {
            format!("max(gateway_ratelimit_snapshot_age_seconds{filter})")
        }
        "ratelimit_snapshot_refresh" => {
            format!(
                "sum by (result) (rate(gateway_ratelimit_snapshot_refresh_total{filter}[{window}s]))"
            )
        }
        "ratelimit_usage_flush" => {
            format!(
                "sum by (result) (rate(gateway_ratelimit_usage_flush_total{filter}[{window}s]))"
            )
        }
        "gateway_quota_usage_ratio" => {
            format!("max by (dimension) (gateway_quota_usage_ratio{filter})")
        }
        "cache_hit_ratio" => format!(
            r#"100 * sum(rate(cache_operations_total{{result="hit"{suffix}}}[{window}s])) / (sum(rate(cache_operations_total{{result=~"hit|miss"{suffix}}}[{window}s])) > 0)"#
        ),
        "cache_operations" => {
            format!("sum by (operation, result) (rate(cache_operations_total{filter}[{window}s]))")
        }
        "cache_operation_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, operation) (rate(cache_operation_duration_seconds_bucket{filter}[{window}s]))) * 1000"
        ),
        "gateway_crypto_cache" => {
            format!("sum by (result) (rate(gateway_crypto_cache_total{filter}[{window}s]))")
        }
        "bypass_config_cache" => {
            format!("sum by (result) (rate(bypass_config_cache_total{filter}[{window}s]))")
        }
        _ => return None,
    })
}

/// 步骤 22：证书 / License / 变更相关指标（12.1 / 12.2）。
const ASSETS_CATALOG: &[(&str, &str, &str, &str)] = &[
    ("cert_active_count", "活跃证书数", "count", "line"),
    (
        "cert_issuance",
        "证书签发速率（按 result / type）",
        "ops/s",
        "line",
    ),
    (
        "tls_cert_expiry_days",
        "TLS 证书剩余天数（按 service）",
        "days",
        "line",
    ),
    ("route_reload_total", "路由热更新次数", "ops/s", "line"),
    ("route_version", "网关路由版本", "version", "line"),
    ("connector_publish_total", "连接器发布次数", "ops/s", "line"),
    (
        "build_info",
        "服务构建信息（版本 / git_sha）",
        "info",
        "line",
    ),
];

pub(super) fn metric_catalog_assets() -> Vec<MetricCatalogItem> {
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

#[cfg(test)]
pub(super) fn assets_query(metric: &str, window: u64) -> Option<String> {
    assets_query_with_filter(metric, window, "")
}

pub(super) fn assets_query_with_filter(metric: &str, window: u64, filter: &str) -> Option<String> {
    Some(match metric {
        "cert_active_count" => format!("max(cert_active_count{filter})"),
        "cert_issuance" => {
            format!("sum by (result, type) (rate(cert_issuance_total{filter}[{window}s]))")
        }
        "tls_cert_expiry_days" => {
            format!(
                "(max by (service) (mazbri_tls_cert_expiry_timestamp{filter}) - time()) / 86400"
            )
        }
        "route_reload_total" => {
            format!("sum by (result) (rate(gateway_route_reload_total{filter}[{window}s]))")
        }
        "route_version" => format!("max(gateway_route_version{filter})"),
        "connector_publish_total" => {
            format!("sum by (result) (rate(connector_publish_total{filter}[{window}s]))")
        }
        "build_info" => {
            format!("max by (service, version, git_sha) (mazbri_build_info{filter})")
        }
        _ => return None,
    })
}

/// 步骤 12 业务埋点：网关超时 / 重试、鉴权、缓存、License、管道新鲜度。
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
        "auth_key_validation",
        "API Key 校验速率（按 result）",
        "ops/s",
        "line",
    ),
    (
        "auth_token_issuance",
        "令牌签发速率（按 operation）",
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

pub(super) fn metric_catalog_business() -> Vec<MetricCatalogItem> {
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

fn business_query_with_filter(metric: &str, window: u64, filter: &str) -> Option<String> {
    Some(match metric {
        "gateway_upstream_timeouts" => format!(
            "sum by (mode, phase) (rate(gateway_upstream_timeouts_total{filter}[{window}s]))"
        ),
        "gateway_retries" => {
            format!("sum by (mode, reason) (rate(gateway_retry_total{filter}[{window}s]))")
        }
        "auth_key_validation" => {
            format!("sum by (result) (rate(auth_key_validation_total{filter}[{window}s]))")
        }
        "auth_token_issuance" => {
            format!("sum by (operation) (rate(auth_token_issuance_total{filter}[{window}s]))")
        }
        "auth_failures" => {
            format!("sum by (reason) (rate(auth_failures_total{filter}[{window}s]))")
        }
        "cache_entries" => format!("sum(cache_entries{filter})"),
        "cache_memory_mb" => format!("sum(cache_memory_bytes{filter}) / 1048576"),
        "license_expiry_days" => {
            format!("(max(mazbri_license_expiry_timestamp{filter}) - time()) / 86400")
        }
        "license_usage_ratio" => format!(
            "100 * max by (resource) (mazbri_license_usage{filter}) / (max by (resource) (mazbri_license_limit{filter}) > 0)"
        ),
        "pipeline_freshness_seconds" => {
            format!("max by (store, table) (mazbri_pipeline_freshness_seconds{filter})")
        }
        _ => return None,
    })
}

pub(super) fn metric_catalog_traffic() -> Vec<MetricCatalogItem> {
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

pub(super) fn metric_catalog_upstream_billing() -> Vec<MetricCatalogItem> {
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

#[derive(Debug, Clone, Copy)]
pub(super) enum ErrorClass {
    All,
    Client,
    Server,
}

pub(super) fn business_qps_query(window: u64) -> String {
    format!("sum(rate(api_proxy_requests_total[{window}s]))")
}

/// 业务错误率；分母 `> 0` 过滤，无流量时无值（按 0 显示），不再被 `clamp_min` 压低。
pub(super) fn business_error_rate_query(class: ErrorClass, window: u64) -> String {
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

pub(super) fn summarize_request_rates(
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
pub(super) fn compute_histogram_quantile(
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

pub(super) fn business_latency_quantile_query(quantile: f64, window: u64) -> String {
    format!(
        "histogram_quantile({quantile}, sum(rate(api_proxy_duration_seconds_bucket[{window}s])) by (le))"
    )
}

#[cfg(test)]
pub(super) fn build_metric_query(
    metric: &str,
    service: Option<&str>,
    targets: &[ServiceMetricTarget],
    window: u64,
    scope: &ContainerScope,
) -> Result<String> {
    build_metric_query_with_instance(metric, service, None, targets, window, scope)
}

pub(super) fn build_metric_query_with_instance(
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
    let service_key = service.map(str::trim).filter(|s| !s.is_empty());
    Ok(match metric {
        // 业务口径只来自网关代理请求，与 service 过滤无关。
        "qps" => business_qps_query(window),
        "error_rate" => business_error_rate_query(ErrorClass::All, window),
        "error_rate_4xx" => business_error_rate_query(ErrorClass::Client, window),
        "error_rate_5xx" => business_error_rate_query(ErrorClass::Server, window),
        "service_qps" => service_red_qps_query(service_key, group_by, &filter, window),
        "service_error_rate" => {
            service_red_error_rate_query(service_key, group_by, &filter, window)
        }
        "p50_latency_ms" | "p95_latency_ms" | "p99_latency_ms" => {
            let q = match metric {
                "p50_latency_ms" => 0.50,
                "p95_latency_ms" => 0.95,
                _ => 0.99,
            };
            if filter.is_empty() {
                business_latency_quantile_query(q, window)
            } else {
                service_red_latency_query(service_key, q, split_by_instance, &filter, window)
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
            "histogram_quantile(0.95, sum by (le, product_id) (rate(gateway_platform_local_seconds_bucket{filter}[{window}s]))) * 1000"
        ),
        other => {
            return upstream_billing_query_with_filter(other, window, &filter)
                .or_else(|| flow_cache_query_with_filter(other, window, &filter))
                .or_else(|| business_query_with_filter(other, window, &filter))
                .or_else(|| assets_query_with_filter(other, window, &filter))
                .or_else(|| infra_query(other, window, scope))
                .ok_or_else(|| AnalyticsError::Config(format!("Unsupported metric: {other}")));
        }
    })
}

fn service_red_qps_query(
    service: Option<&str>,
    group_by: &str,
    filter: &str,
    window: u64,
) -> String {
    match service {
        Some("mazbri-bypass") => {
            format!("sum by ({group_by}) (rate(bypass_upstream_requests_total{filter}[{window}s]))")
        }
        Some("mazbri-auth") => {
            format!("sum by ({group_by}) (rate(auth_key_validation_total{filter}[{window}s]))")
        }
        Some("mazbri-cache") => {
            format!("sum by ({group_by}) (rate(cache_operations_total{filter}[{window}s]))")
        }
        _ => format!(
            "sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION}{}}}[{window}s]))",
            label_filter_suffix(filter)
        ),
    }
}

fn service_red_error_rate_query(
    service: Option<&str>,
    group_by: &str,
    filter: &str,
    window: u64,
) -> String {
    let suffix = label_filter_suffix(filter);
    match service {
        Some("mazbri-bypass") => format!(
            r#"100 * (sum by ({group_by}) (rate(bypass_upstream_requests_total{{result!="ok"{suffix}}}[{window}s])) or (0 * sum by ({group_by}) (rate(bypass_upstream_requests_total{filter}[{window}s])))) / (sum by ({group_by}) (rate(bypass_upstream_requests_total{filter}[{window}s])) > 0)"#
        ),
        Some("mazbri-auth") => format!(
            r#"100 * (sum by ({group_by}) (rate(auth_key_validation_total{{result!="valid"{suffix}}}[{window}s])) or (0 * sum by ({group_by}) (rate(auth_key_validation_total{filter}[{window}s])))) / (sum by ({group_by}) (rate(auth_key_validation_total{filter}[{window}s])) > 0)"#
        ),
        Some("mazbri-cache") => format!(
            r#"100 * (sum by ({group_by}) (rate(cache_operations_total{{result="error"{suffix}}}[{window}s])) or (0 * sum by ({group_by}) (rate(cache_operations_total{filter}[{window}s])))) / (sum by ({group_by}) (rate(cache_operations_total{filter}[{window}s])) > 0)"#
        ),
        _ => format!(
            r#"100 * (sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION},status=~"5.."{suffix}}}[{window}s])) or (0 * sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION}{suffix}}}[{window}s])))) / (sum by ({group_by}) (rate(http_requests_total{{{PROBE_EXCLUSION}{suffix}}}[{window}s])) > 0)"#
        ),
    }
}

fn service_red_latency_query(
    service: Option<&str>,
    q: f64,
    split_by_instance: bool,
    filter: &str,
    window: u64,
) -> String {
    let bucket_metric = match service {
        Some("mazbri-bypass") => "bypass_upstream_duration_seconds_bucket",
        Some("mazbri-auth") => "auth_validation_duration_seconds_bucket",
        Some("mazbri-cache") => "cache_operation_duration_seconds_bucket",
        _ => "http_request_duration_seconds_bucket",
    };
    let by_clause = if split_by_instance {
        "le, instance"
    } else {
        "le"
    };
    format!(
        "histogram_quantile({q}, sum(rate({bucket_metric}{filter}[{window}s])) by ({by_clause}))"
    )
}

/// 上游、熔断与计费链路指标（步骤 07 页面 3.2 / 6.1）。
fn upstream_billing_query_with_filter(metric: &str, window: u64, filter: &str) -> Option<String> {
    Some(match metric {
        "breaker_state" => format!("max by (channel_code, name) (circuit_breaker_state{filter})"),
        "cbpro_state" => format!("max(cbpro_current_state{filter})"),
        "cbpro_transitions" => {
            format!(
                "sum by (to_state) (increase(cbpro_state_transitions_total{filter}[{window}s]))"
            )
        }
        "cbpro_protection_triggers" => {
            format!(
                "sum by (trigger_type) (rate(cbpro_protection_triggers_total{filter}[{window}s]))"
            )
        }
        "upstream_attempts" => {
            format!(
                "sum by (mode, result) (rate(gateway_upstream_attempts_total{filter}[{window}s]))"
            )
        }
        "upstream_wait_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, product_id) (rate(gateway_upstream_wait_seconds_bucket{filter}[{window}s]))) * 1000"
        ),
        "h2_streams_in_use" => {
            format!("sum by (endpoint) (gateway_upstream_h2_streams_in_use{filter})")
        }
        "h2_connects" => format!(
            "sum by (reason, result) (increase(gateway_upstream_h2_connects_total{filter}[{window}s]))"
        ),
        "h2_errors" => {
            format!("sum by (kind) (rate(gateway_upstream_h2_errors_total{filter}[{window}s]))")
        }
        "h2_ready_wait_p95_ms" => format!(
            "histogram_quantile(0.95, sum by (le, endpoint) (rate(gateway_upstream_h2_ready_wait_seconds_bucket{filter}[{window}s]))) * 1000"
        ),
        "bypass_upstream_qps" => {
            format!(
                "sum by (method, result) (rate(bypass_upstream_requests_total{filter}[{window}s]))"
            )
        }
        "billing_charge_batches" => {
            format!("sum by (result) (rate(billing_charge_batch_total{filter}[{window}s]))")
        }
        "billing_charge_items" => {
            format!("sum by (result) (rate(billing_charge_batch_items_total{filter}[{window}s]))")
        }
        "billing_outbox_pending" => format!("sum by (stage) (billing_outbox_pending{filter})"),
        "billing_oldest_pending_age" => {
            format!("max by (stage) (billing_oldest_pending_age_seconds{filter})")
        }
        "billing_charge_failures" => {
            format!("sum by (reason) (rate(billing_charge_failures_total{filter}[{window}s]))")
        }
        "billing_dead_letters" => format!("sum by (stage) (billing_dead_letters{filter})"),
        "billing_charge_lag_p50_ms" | "billing_charge_lag_p99_ms" => {
            let q = if metric == "billing_charge_lag_p50_ms" {
                0.50
            } else {
                0.99
            };
            format!(
                "histogram_quantile({q}, sum by (le) (rate(billing_charge_lag_seconds_bucket{filter}[{window}s]))) * 1000"
            )
        }
        "billing_deductions" => {
            format!("sum by (result) (rate(billing_deductions_total{filter}[{window}s]))")
        }
        "balance_precheck" => {
            format!(
                "sum by (source, result) (rate(gateway_balance_precheck_total{filter}[{window}s]))"
            )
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
