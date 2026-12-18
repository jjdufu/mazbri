//! 步骤 21：服务拓扑——静态骨架 + 指标边 / span 边 / CH 上游边合并。
use crate::clickhouse::ClickHouseClient;
use crate::clickhouse::traces::{DependencyEdge, DependencyGraph, EdgeKind};
use crate::greptimedb::GreptimeDBClient;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// 拓扑节点。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TopologyNode {
    pub id: String,
    /// `client` / `service` / `middleware` / `upstream`
    pub kind: String,
    /// `green` / `yellow` / `red` / `unknown`
    pub health: String,
}

/// 拓扑边（带 QPS / 错误率 / P99；伴随查询失败时标为未知降级态，不伪造 0.0%）。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TopologyEdge {
    pub source: String,
    pub target: String,
    /// `rpc` / `storage` / `upstream`
    pub kind: String,
    /// `metric` / `metric_degraded` / `span` / `request_log` / `static`
    pub origin: String,
    pub qps: f64,
    /// 错误率；未知或伴随错误率查询失败时为 `None`（绝不伪造 `0.0`）。
    pub error_rate: Option<f64>,
    pub p99_ms: f64,
    pub calls: u64,
    pub errors: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub degraded: bool,
}

/// 合并后的拓扑图。
#[derive(Debug, Clone, Serialize)]
pub struct TopologyGraph {
    pub start: i64,
    pub end: i64,
    pub nodes: Vec<TopologyNode>,
    pub edges: Vec<TopologyEdge>,
}

const SERVICES: &[&str] = &[
    "mazbri-gateway",
    "mazbri-auth",
    "mazbri-ratelimit",
    "mazbri-cache",
    "mazbri-cbpro",
    "mazbri-cbpro-ext",
    "mazbri-billing",
    "mazbri-bypass",
    "mazbri-analytics",
    "mazbri-mgmt",
    "mazbri-cert",
];

const MIDDLEWARE: &[&str] = &["postgres", "redis", "redpanda", "clickhouse", "greptimedb"];

fn ratio_u64(numer: u64, denom: u64) -> f64 {
    if denom == 0 {
        return 0.0;
    }
    let n = u32::try_from(numer.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
    let d = u32::try_from(denom.min(u64::from(u32::MAX)))
        .unwrap_or(u32::MAX)
        .max(1);
    f64::from(n) / f64::from(d)
}

fn window_secs_f64(start: i64, end: i64) -> f64 {
    let secs = (end - start).max(1);
    let capped = i32::try_from(secs.min(i64::from(i32::MAX))).unwrap_or(i32::MAX);
    f64::from(capped.max(1))
}

/// 网关 → 内部服务的静态骨架边。
#[must_use]
pub fn static_skeleton_edges() -> Vec<TopologyEdge> {
    let mut edges = vec![TopologyEdge {
        source: "client".into(),
        target: "mazbri-gateway".into(),
        kind: "rpc".into(),
        origin: "static".into(),
        qps: 0.0,
        error_rate: None,
        p99_ms: 0.0,
        calls: 0,
        errors: 0,
        degraded: false,
    }];
    for svc in [
        "mazbri-auth",
        "mazbri-ratelimit",
        "mazbri-cache",
        "mazbri-cbpro",
        "mazbri-billing",
        "mazbri-bypass",
    ] {
        edges.push(TopologyEdge {
            source: "mazbri-gateway".into(),
            target: svc.into(),
            kind: "rpc".into(),
            origin: "static".into(),
            qps: 0.0,
            error_rate: None,
            p99_ms: 0.0,
            calls: 0,
            errors: 0,
            degraded: false,
        });
    }
    edges
}

fn node_kind(id: &str) -> &'static str {
    if id == "client" {
        "client"
    } else if id.starts_with("upstream:") || id == "upstream" {
        "upstream"
    } else if MIDDLEWARE.contains(&id) {
        "middleware"
    } else {
        "service"
    }
}

fn health_of(error_rate: f64, has_traffic: bool, has_degraded: bool) -> &'static str {
    if has_traffic && error_rate >= 0.05 {
        return "red";
    }
    if has_traffic && error_rate >= 0.01 {
        return "yellow";
    }
    if has_degraded || !has_traffic {
        return "unknown";
    }
    "green"
}

fn edge_key(e: &TopologyEdge) -> (String, String, String) {
    (e.source.clone(), e.target.clone(), e.kind.clone())
}

/// 同源优先：`metric` > `request_log` > `span` > `metric_degraded` > `static`。
fn origin_rank(origin: &str) -> u8 {
    match origin {
        "metric" => 4,
        "request_log" => 3,
        "span" => 2,
        "metric_degraded" => 1,
        _ => 0,
    }
}

/// 合并边：同 (source,target,kind) 保留更高优先级来源；calls/errors 取较大者。
#[must_use]
pub fn merge_edges(parts: Vec<Vec<TopologyEdge>>) -> Vec<TopologyEdge> {
    let mut map: BTreeMap<(String, String, String), TopologyEdge> = BTreeMap::new();
    for batch in parts {
        for edge in batch {
            let key = edge_key(&edge);
            match map.get_mut(&key) {
                None => {
                    map.insert(key, edge);
                }
                Some(existing) => {
                    if origin_rank(&edge.origin) > origin_rank(&existing.origin) {
                        let prev_calls = existing.calls;
                        let prev_errors = existing.errors;
                        *existing = edge;
                        existing.calls = existing.calls.max(prev_calls);
                        existing.errors = existing.errors.max(prev_errors);
                    } else {
                        existing.calls = existing.calls.max(edge.calls);
                        existing.errors = existing.errors.max(edge.errors);
                        if existing.qps <= 0.0 && edge.qps > 0.0 {
                            existing.qps = edge.qps;
                        }
                        if existing.p99_ms <= 0.0 && edge.p99_ms > 0.0 {
                            existing.p99_ms = edge.p99_ms;
                        }
                        if let Some(new_rate) = edge.error_rate
                            && existing
                                .error_rate
                                .is_none_or(|cur| cur <= 0.0 && new_rate > 0.0)
                        {
                            existing.error_rate = Some(new_rate);
                        }
                    }
                }
            }
        }
    }
    let mut edges: Vec<_> = map.into_values().collect();
    edges.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then(
                b.qps
                    .partial_cmp(&a.qps)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(a.source.cmp(&b.source))
    });
    edges
}

fn build_nodes(edges: &[TopologyEdge]) -> Vec<TopologyNode> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    ids.insert("client".into());
    for s in SERVICES {
        ids.insert((*s).into());
    }
    for m in MIDDLEWARE {
        ids.insert((*m).into());
    }
    // (max_known_error_rate, has_known_traffic, has_degraded)
    let mut traffic: BTreeMap<String, (f64, bool, bool)> = BTreeMap::new();
    for e in edges {
        ids.insert(e.source.clone());
        ids.insert(e.target.clone());
        let entry = traffic
            .entry(e.target.clone())
            .or_insert((0.0, false, false));
        if e.degraded {
            entry.2 = true;
        }
        if e.calls > 0 || e.qps > 0.0 {
            if let Some(rate) = e.error_rate {
                entry.1 = true;
                entry.0 = entry.0.max(rate);
            } else {
                entry.2 = true;
            }
        }
    }
    ids.into_iter()
        .map(|id| {
            let (err, has, degraded) = traffic.get(&id).copied().unwrap_or((0.0, false, false));
            TopologyNode {
                kind: node_kind(&id).into(),
                health: health_of(err, has, degraded).into(),
                id,
            }
        })
        .collect()
}

fn from_dependency_edge(e: &DependencyEdge, origin: &str, window_secs: f64) -> TopologyEdge {
    let calls_f = f64::from(u32::try_from(e.calls.min(u64::from(u32::MAX))).unwrap_or(u32::MAX));
    let qps = if window_secs > 0.0 {
        calls_f / window_secs
    } else {
        0.0
    };
    let error_rate = Some(ratio_u64(e.errors, e.calls));
    TopologyEdge {
        source: e.source.clone(),
        target: e.target.clone(),
        kind: match e.kind {
            EdgeKind::Rpc => "rpc",
            EdgeKind::Storage => "storage",
            EdgeKind::Upstream => "upstream",
        }
        .into(),
        origin: origin.into(),
        qps,
        error_rate,
        p99_ms: e.p99_ms,
        calls: e.calls,
        errors: e.errors,
        degraded: false,
    }
}

fn label(map: &BTreeMap<String, String>, key: &str) -> String {
    map.get(key).cloned().unwrap_or_default()
}

/// 从 `PromQL` 向量组装 RPC 边。伴随查询为 `None` 时标为未知降级态，禁止伪造 `0.0%`。
#[must_use]
pub fn rpc_edges_from_vectors(
    qps: &[(BTreeMap<String, String>, f64)],
    err_qps: Option<&[(BTreeMap<String, String>, f64)]>,
    p99: Option<&[(BTreeMap<String, String>, f64)]>,
) -> Vec<TopologyEdge> {
    let err_map = err_qps.map(|series| {
        let mut map: BTreeMap<(String, String), f64> = BTreeMap::new();
        for (labels, value) in series {
            let from_svc = label(labels, "caller");
            let to_svc = label(labels, "callee");
            if !from_svc.is_empty() && !to_svc.is_empty() {
                map.insert((from_svc, to_svc), *value);
            }
        }
        map
    });
    let p99_map = p99.map(|series| {
        let mut map: BTreeMap<(String, String), f64> = BTreeMap::new();
        for (labels, value) in series {
            let from_svc = label(labels, "caller");
            let to_svc = label(labels, "callee");
            if !from_svc.is_empty() && !to_svc.is_empty() {
                map.insert((from_svc, to_svc), *value * 1000.0);
            }
        }
        map
    });
    let degraded = err_map.is_none() || p99_map.is_none();
    let origin = if degraded {
        "metric_degraded"
    } else {
        "metric"
    };
    let mut out = Vec::new();
    for (labels, value) in qps {
        let from_svc = label(labels, "caller");
        let to_svc = label(labels, "callee");
        if from_svc.is_empty() || to_svc.is_empty() || !value.is_finite() || *value <= 0.0 {
            continue;
        }
        let error_rate = err_map.as_ref().map(|map| {
            let e_qps = map
                .get(&(from_svc.clone(), to_svc.clone()))
                .copied()
                .unwrap_or(0.0);
            if *value > 0.0 {
                (e_qps / *value).clamp(0.0, 1.0)
            } else {
                0.0
            }
        });
        let p99_ms = p99_map
            .as_ref()
            .and_then(|map| map.get(&(from_svc.clone(), to_svc.clone())).copied())
            .unwrap_or(0.0);
        out.push(TopologyEdge {
            source: from_svc,
            target: to_svc,
            kind: "rpc".into(),
            origin: origin.into(),
            qps: *value,
            error_rate,
            p99_ms,
            calls: 0,
            errors: 0,
            degraded,
        });
    }
    out
}

/// 从 `PromQL` 向量组装依赖（storage）边。伴随查询为 `None` 时标为未知降级态，禁止伪造 `0.0%`。
#[must_use]
pub fn dep_edges_from_vectors(
    count_qps: &[(BTreeMap<String, String>, f64)],
    err_qps: Option<&[(BTreeMap<String, String>, f64)]>,
    p99: Option<&[(BTreeMap<String, String>, f64)]>,
) -> Vec<TopologyEdge> {
    let err_map = err_qps.map(|series| {
        let mut map: BTreeMap<(String, String), f64> = BTreeMap::new();
        for (labels, value) in series {
            let service = label(labels, "service");
            let dep = normalize_dep(&label(labels, "dep"));
            if !service.is_empty() && !dep.is_empty() {
                *map.entry((service, dep)).or_insert(0.0) += *value;
            }
        }
        map
    });
    let p99_map = p99.map(|series| {
        let mut map: BTreeMap<(String, String), f64> = BTreeMap::new();
        for (labels, value) in series {
            let service = label(labels, "service");
            let dep = normalize_dep(&label(labels, "dep"));
            if !service.is_empty() && !dep.is_empty() {
                map.insert((service, dep), *value * 1000.0);
            }
        }
        map
    });
    let degraded = err_map.is_none() || p99_map.is_none();
    let origin = if degraded {
        "metric_degraded"
    } else {
        "metric"
    };
    let mut qps_map: BTreeMap<(String, String), f64> = BTreeMap::new();
    for (labels, value) in count_qps {
        let service = label(labels, "service");
        let dep = normalize_dep(&label(labels, "dep"));
        if service.is_empty() || dep.is_empty() || !value.is_finite() || *value <= 0.0 {
            continue;
        }
        *qps_map.entry((service, dep)).or_insert(0.0) += *value;
    }
    qps_map
        .into_iter()
        .map(|((service, dep), qps)| {
            let error_rate = err_map.as_ref().map(|map| {
                let e_qps = map
                    .get(&(service.clone(), dep.clone()))
                    .copied()
                    .unwrap_or(0.0);
                if qps > 0.0 {
                    (e_qps / qps).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            });
            let p99_ms = p99_map
                .as_ref()
                .and_then(|map| map.get(&(service.clone(), dep.clone())).copied())
                .unwrap_or(0.0);
            TopologyEdge {
                source: service,
                target: dep,
                kind: "storage".into(),
                origin: origin.into(),
                qps,
                error_rate,
                p99_ms,
                calls: 0,
                errors: 0,
                degraded,
            }
        })
        .collect()
}

fn normalize_dep(dep: &str) -> String {
    match dep {
        "pg" | "postgres" | "pgsql" => "postgres".into(),
        "kafka" | "redpanda" => "redpanda".into(),
        "ch" | "clickhouse" => "clickhouse".into(),
        "greptime" | "greptimedb" => "greptimedb".into(),
        other => other.to_string(),
    }
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct UpstreamAggRow {
    supplier_code: String,
    calls: u64,
    errors: u64,
    p99_ms: f64,
}

fn upstream_sql() -> &'static str {
    "SELECT supplier_code, toUInt64(count()) AS calls, \
     toUInt64(countIf(status_code >= 500 OR error_class IN ('timeout','upstream_error','connect_error'))) AS errors, \
     toFloat64(quantileTDigest(0.99)(duration_us)) / 1000.0 AS p99_ms \
     FROM request_logs FINAL \
     WHERE service = 'mazbri-bypass' AND event_target = 'bypass' \
       AND timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
       AND supplier_code != '' \
     GROUP BY supplier_code \
     ORDER BY calls DESC \
     LIMIT 50"
}

fn ch_upstream_edges(rows: &[UpstreamAggRow], window_secs: f64) -> Vec<TopologyEdge> {
    rows.iter()
        .filter(|r| !r.supplier_code.is_empty())
        .map(|r| {
            let calls_f =
                f64::from(u32::try_from(r.calls.min(u64::from(u32::MAX))).unwrap_or(u32::MAX));
            let qps = if window_secs > 0.0 {
                calls_f / window_secs
            } else {
                0.0
            };
            let error_rate = ratio_u64(r.errors, r.calls);
            TopologyEdge {
                source: "mazbri-bypass".into(),
                target: format!("upstream:{}", r.supplier_code),
                kind: "upstream".into(),
                origin: "request_log".into(),
                qps,
                error_rate: Some(error_rate),
                p99_ms: r.p99_ms,
                calls: r.calls,
                errors: r.errors,
                degraded: false,
            }
        })
        .collect()
}

/// 拓扑查询错误类型，避免 handler 靠字符串嗅探区分未配置与超时。
#[derive(Debug, Clone, thiserror::Error)]
pub enum TopologyError {
    #[error("GreptimeDB 服务不可用")]
    GreptimeUnavailable,
    #[error("拓扑查询超时: {0}")]
    Timeout(String),
    #[error("拓扑查询失败: {0}")]
    QueryFailed(String),
}

fn ensure_any_primary_source_succeeded<A, B, C, D>(
    rpc_qps: &crate::error::Result<A>,
    dep_qps: &crate::error::Result<B>,
    span_res: &crate::error::Result<C>,
    ch_res: &crate::error::Result<D>,
) -> Result<(), TopologyError> {
    if rpc_qps.is_err() && dep_qps.is_err() && span_res.is_err() && ch_res.is_err() {
        tracing::warn!("拓扑：所有主查询（RPC/依赖/Span/上游）全部失败");
        let is_timeout = matches!(rpc_qps, Err(crate::error::AnalyticsError::QueryTimeout(_)))
            || matches!(dep_qps, Err(crate::error::AnalyticsError::QueryTimeout(_)))
            || matches!(span_res, Err(crate::error::AnalyticsError::QueryTimeout(_)))
            || matches!(ch_res, Err(crate::error::AnalyticsError::QueryTimeout(_)));
        if is_timeout {
            return Err(TopologyError::Timeout("拓扑主查询全部超时".to_string()));
        }
        return Err(TopologyError::QueryFailed("拓扑主查询全部失败".to_string()));
    }
    Ok(())
}

async fn build_topology_with_completeness(
    greptime: &GreptimeDBClient,
    clickhouse: &ClickHouseClient,
    start: i64,
    end: i64,
) -> Result<(TopologyGraph, bool), TopologyError> {
    let window_secs = window_secs_f64(start, end);
    let static_edges = static_skeleton_edges();

    let rpc_qps_q = r"sum by (caller, callee) (rate(mazbri_rpc_client_requests_total[5m]))";
    let rpc_err_q =
        r#"sum by (caller, callee) (rate(mazbri_rpc_client_requests_total{code!="ok"}[5m]))"#;
    let rpc_p99_q = r"histogram_quantile(0.99, sum by (caller, callee, le) (rate(mazbri_rpc_client_duration_seconds_bucket[5m])))";
    let dep_qps_q = r"sum by (service, dep) (rate(mazbri_dep_client_duration_seconds_count[5m]))";
    let dep_err_q = r"sum by (service, dep) (rate(mazbri_dep_client_errors_total[5m]))";
    let dep_p99_q = r"histogram_quantile(0.99, sum by (service, dep, le) (rate(mazbri_dep_client_duration_seconds_bucket[5m])))";

    let ch_binds = [
        mazbri_core::list_query::BoundValue::I64(start),
        mazbri_core::list_query::BoundValue::I64(end),
    ];

    let (rpc_qps, rpc_err, rpc_p99, dep_qps, dep_err, dep_p99, span_res, ch_res) = tokio::join!(
        greptime.query_instant_vector(rpc_qps_q),
        greptime.query_instant_vector(rpc_err_q),
        greptime.query_instant_vector(rpc_p99_q),
        greptime.query_instant_vector(dep_qps_q),
        greptime.query_instant_vector(dep_err_q),
        greptime.query_instant_vector(dep_p99_q),
        clickhouse.trace_dependencies(start, end),
        clickhouse.execute_bound_query::<UpstreamAggRow>(upstream_sql(), &ch_binds),
    );

    ensure_any_primary_source_succeeded(&rpc_qps, &dep_qps, &span_res, &ch_res)?;

    let mut complete = true;
    if let Err(ref e) = rpc_qps {
        complete = false;
        tracing::warn!(error = %e, "拓扑：RPC QPS 指标查询失败");
    }
    if let Err(ref e) = rpc_err {
        complete = false;
        tracing::warn!(error = %e, "拓扑：RPC 错误率伴随查询失败，边将标记为未知降级态");
    }
    if let Err(ref e) = rpc_p99 {
        complete = false;
        tracing::warn!(error = %e, "拓扑：RPC P99 伴随查询失败，边将标记为未知降级态");
    }
    if let Err(ref e) = dep_qps {
        complete = false;
        tracing::warn!(error = %e, "拓扑：依赖 QPS 指标查询失败");
    }
    if let Err(ref e) = dep_err {
        complete = false;
        tracing::warn!(error = %e, "拓扑：依赖错误率伴随查询失败，边将标记为未知降级态");
    }
    if let Err(ref e) = dep_p99 {
        complete = false;
        tracing::warn!(error = %e, "拓扑：依赖 P99 伴随查询失败，边将标记为未知降级态");
    }

    let metric_rpc = rpc_qps.as_deref().map_or_else(
        |_| Vec::new(),
        |qps| rpc_edges_from_vectors(qps, rpc_err.as_deref().ok(), rpc_p99.as_deref().ok()),
    );
    let metric_dep = dep_qps.as_deref().map_or_else(
        |_| Vec::new(),
        |qps| dep_edges_from_vectors(qps, dep_err.as_deref().ok(), dep_p99.as_deref().ok()),
    );

    let span_edges = match span_res {
        Ok(DependencyGraph { edges, .. }) => edges
            .iter()
            .map(|e| from_dependency_edge(e, "span", window_secs))
            .collect::<Vec<_>>(),
        Err(e) => {
            complete = false;
            tracing::warn!(error = %e, "拓扑：span 依赖边不可用");
            Vec::new()
        }
    };

    let ch_edges = match ch_res {
        Ok(rows) => ch_upstream_edges(&rows, window_secs),
        Err(e) => {
            complete = false;
            tracing::warn!(error = %e, "拓扑：CH 上游边不可用");
            Vec::new()
        }
    };

    let edges = merge_edges(vec![
        static_edges,
        metric_rpc,
        metric_dep,
        span_edges,
        ch_edges,
    ]);
    let nodes = build_nodes(&edges);
    Ok((
        TopologyGraph {
            start,
            end,
            nodes,
            edges,
        },
        complete,
    ))
}

/// 构建拓扑：静态 + 指标 + span + CH 上游。
///
/// # Errors
///
/// `GreptimeDB` / `ClickHouse` 主查询全部失败时返回错误。
pub async fn build_topology(
    greptime: &GreptimeDBClient,
    clickhouse: &ClickHouseClient,
    start: i64,
    end: i64,
) -> Result<TopologyGraph, TopologyError> {
    Box::pin(build_topology_with_completeness(
        greptime, clickhouse, start, end,
    ))
    .await
    .map(|(graph, _)| graph)
}

#[derive(Debug)]
enum TopologyCacheBypass {
    Degraded(TopologyGraph),
    Failed(TopologyError),
}

/// 供 handler 使用的薄包装（完整结果缓存，降级结果跳过写缓存）。
///
/// # Errors
///
/// `GreptimeDB` 未配置或主查询全部失败时返回错误。
pub async fn query_topology(
    greptime: Option<Arc<GreptimeDBClient>>,
    clickhouse: Arc<ClickHouseClient>,
    start: i64,
    end: i64,
) -> Result<TopologyGraph, TopologyError> {
    let Some(gt) = greptime.as_deref() else {
        return Err(TopologyError::GreptimeUnavailable);
    };
    let key = ((start / 30) * 30, (end / 30) * 30);
    match gt
        .caches
        .topology
        .try_get_with(key, async {
            match Box::pin(build_topology_with_completeness(
                gt,
                clickhouse.as_ref(),
                start,
                end,
            ))
            .await
            {
                Ok((graph, true)) => Ok(Arc::new(graph)),
                Ok((graph, false)) => Err(TopologyCacheBypass::Degraded(graph)),
                Err(err) => Err(TopologyCacheBypass::Failed(err)),
            }
        })
        .await
    {
        Ok(cached) => Ok((*cached).clone()),
        Err(err) => match err.as_ref() {
            TopologyCacheBypass::Degraded(graph) => Ok(graph.clone()),
            TopologyCacheBypass::Failed(err) => Err(err.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_prefers_metric_over_static() {
        let static_e = vec![TopologyEdge {
            source: "mazbri-gateway".into(),
            target: "mazbri-auth".into(),
            kind: "rpc".into(),
            origin: "static".into(),
            qps: 0.0,
            error_rate: None,
            p99_ms: 0.0,
            calls: 0,
            errors: 0,
            degraded: false,
        }];
        let metric_e = vec![TopologyEdge {
            source: "mazbri-gateway".into(),
            target: "mazbri-auth".into(),
            kind: "rpc".into(),
            origin: "metric".into(),
            qps: 12.5,
            error_rate: Some(0.02),
            p99_ms: 40.0,
            calls: 13,
            errors: 1,
            degraded: false,
        }];
        let merged = merge_edges(vec![static_e, metric_e]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].origin, "metric");
        assert!((merged[0].qps - 12.5).abs() < f64::EPSILON);
        assert!((merged[0].error_rate.expect("rate") - 0.02).abs() < f64::EPSILON);
    }

    #[test]
    fn health_thresholds() {
        assert_eq!(health_of(0.0, false, false), "unknown");
        assert_eq!(health_of(0.0, true, true), "unknown");
        assert_eq!(health_of(0.0, true, false), "green");
        assert_eq!(health_of(0.02, true, false), "yellow");
        assert_eq!(health_of(0.1, true, false), "red");
    }

    #[test]
    fn normalize_dep_aliases() {
        assert_eq!(normalize_dep("pg"), "postgres");
        assert_eq!(normalize_dep("kafka"), "redpanda");
        assert_eq!(normalize_dep("ch"), "clickhouse");
    }

    #[test]
    fn rpc_edges_compute_error_rate_and_mark_degraded_on_companion_failure() {
        let mut ok = BTreeMap::new();
        ok.insert("caller".into(), "mazbri-gateway".into());
        ok.insert("callee".into(), "mazbri-auth".into());
        let err = ok.clone();
        let qps = vec![(ok, 10.0)];
        let err_qps = vec![(err, 1.0)];
        let edges = rpc_edges_from_vectors(&qps, Some(&err_qps), Some(&[]));
        assert_eq!(edges.len(), 1);
        assert!((edges[0].error_rate.expect("rate") - 0.1).abs() < 1e-9);
        assert_eq!(edges[0].origin, "metric");
        assert!(!edges[0].degraded);

        let degraded = rpc_edges_from_vectors(&qps, None, Some(&[]));
        assert_eq!(degraded.len(), 1);
        assert_eq!(degraded[0].error_rate, None);
        assert!(degraded[0].degraded);
        assert_eq!(degraded[0].origin, "metric_degraded");
        let nodes = build_nodes(&degraded);
        let auth_node = nodes
            .iter()
            .find(|n| n.id == "mazbri-auth")
            .expect("auth node");
        assert_eq!(auth_node.health, "unknown");
    }

    #[test]
    fn upstream_sql_uses_final_utc_and_bypass_source() {
        let sql = upstream_sql();
        assert!(sql.contains("FROM request_logs FINAL"));
        assert!(sql.contains("service = 'mazbri-bypass' AND event_target = 'bypass'"));
        assert!(sql.contains("toDateTime(?, 'UTC')"));
        let edges = ch_upstream_edges(
            &[UpstreamAggRow {
                supplier_code: "upupt".into(),
                calls: 10,
                errors: 1,
                p99_ms: 42.0,
            }],
            10.0,
        );
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].source, "mazbri-bypass");
        assert_eq!(edges[0].target, "upstream:upupt");
    }

    #[test]
    fn skeleton_includes_client_and_gateway_fanout() {
        let edges = static_skeleton_edges();
        assert!(
            edges
                .iter()
                .any(|e| e.source == "client" && e.target == "mazbri-gateway")
        );
        assert!(edges.iter().any(|e| e.target == "mazbri-bypass"));
        assert_eq!(edges.iter().filter(|e| e.origin == "static").count(), 7);
    }
}
