use super::gateway::{build_metric_query_with_instance, gate_traffic};
use super::{
    MetricCatalogItem, MetricOverview, MetricQueryParams, MetricSeries, REALTIME_LOOKBACK_SECS,
    RealtimeStatus, ServiceMetricTarget, metric_catalog, now_unix, overview_window, rate_window,
    resolve_timeseries_step,
};
use crate::error::{AnalyticsError, Result};
use crate::greptimedb::client::GreptimeDBClient;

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

    async fn load_error_budget_snapshot(&self) -> (Option<String>, Option<f64>) {
        let budget_series = match self
            .query_instant_vector("mazbri_slo_error_budget_remaining")
            .await
        {
            Ok(series) => series,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to query mazbri_slo_error_budget_remaining from GreptimeDB"
                );
                Vec::new()
            }
        };
        pick_worst_error_budget(budget_series)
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
}

pub(super) fn pick_worst_error_budget(
    budget_series: Vec<(std::collections::BTreeMap<String, String>, f64)>,
) -> (Option<String>, Option<f64>) {
    budget_series
        .into_iter()
        .filter(|(_, v)| v.is_finite())
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or((None, None), |(labels, v)| {
            (labels.get("slo").cloned(), Some(v))
        })
}
