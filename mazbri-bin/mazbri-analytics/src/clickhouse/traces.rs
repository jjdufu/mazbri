//! Trace 查询：基于 `ClickHouse` `otel_traces` 与 `otel_traces_trace_id_ts` 表的检索、span 树与服务依赖聚合。
//!
//! - 检索：默认走入口 span 两阶段快路径（命中主排序键前缀 `(service_name, span_name, toUnixTimestamp(timestamp))`）；
//!   带跨子 span 过滤（`errors_only`、耗时范围、下游服务或显式 `trace_ids`）时走受限窗口全量聚合；
//! - 详情：先查 `otel_traces_trace_id_ts` 精准定位单日分区时间窗，再并行查询主表全量 Span 与计费批处理回链；
//! - 依赖：`parent_span_id` 自关联得到跨服务调用边，另从 CLIENT span 推出 Redis / PG 依赖，
//!   从网关 `upstream.attempt`（含顶层 `supplier_code` 列）与其下游 bypass span 推出 bypass → 上游供应商边。

use super::ClickHouseClient;
use crate::error::{AnalyticsError, Result};
use mazbri_core::list_query::{BoundCond, BoundValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// trace 主表名。
const TRACE_TABLE: &str = "otel_traces";
/// trace 入口检索索引表名（仅含 `request` 与 `billing.*` 入口 Span）。
const TRACE_ENTRY_TABLE: &str = "otel_traces_entry";
/// `trace_id` 时间定位索引表名。
const TRACE_ID_TS_TABLE: &str = "otel_traces_trace_id_ts";
/// 检索默认每页条数。
pub const DEFAULT_SEARCH_PAGE_SIZE: u32 = 20;
/// 检索单页条数上限。
pub const MAX_SEARCH_PAGE_SIZE: u32 = 100;
/// 单条 trace 最多返回的 span 数。
const MAX_TRACE_SPANS: u32 = 5_000;
/// 计费 worker 回链查询窗口：原请求开始后的秒数。
const BILLING_LINK_WINDOW_SECS: i64 = 2 * 3_600;
/// 计费服务名。
const BILLING_SERVICE: &str = "mazbri-billing";
const STATUS_ERROR: &str = "STATUS_CODE_ERROR";
/// 索引时间窗向两侧扩充的余量（秒）。
const INDEX_WINDOW_SLACK_SECS: i64 = 5;

/// 校验 W3C trace id（32 位十六进制）。
///
/// # Errors
///
/// 格式不符时返回错误。
pub fn validate_trace_id(raw: &str) -> std::result::Result<String, String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(format!("trace_id 格式无效: {raw}"))
    }
}

/// 校验服务名（字母、数字、`-`、`_`、`.`，最长 64）。
///
/// # Errors
///
/// 格式不符时返回错误。
pub fn validate_service_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    if !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Ok(name.to_string())
    } else {
        Err(format!("service 格式无效: {raw}"))
    }
}

/// 检索条件（已校验）。
#[derive(Debug, Clone, Default)]
pub struct TraceSearchFilter {
    /// Unix 秒，含。
    pub start: i64,
    /// Unix 秒，不含。
    pub end: i64,
    /// 已由 `trace_id` / `request_id` / 租户 / 产品解析出的候选 trace。
    pub trace_ids: Option<Vec<String>>,
    pub service: Option<String>,
    pub min_duration_ms: Option<u64>,
    pub max_duration_ms: Option<u64>,
    pub errors_only: bool,
    /// 默认排除管理后台自巡检与 `mazbri-cert` 内部同步/探针根链路。
    pub exclude_internal: bool,
    /// 页码（从 1 开始）。
    pub page: u32,
    /// 每页条数。
    pub page_size: u32,
}

/// 检索分页结果。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TraceSearchPage {
    pub total: u64,
    pub has_more: bool,
    pub page: u32,
    pub page_size: u32,
    pub traces: Vec<TraceSummary>,
}

/// 检索结果行。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TraceSummary {
    pub trace_id: String,
    /// 开始时间（Unix 毫秒）。
    pub start_ms: f64,
    pub duration_ms: f64,
    pub span_count: u64,
    pub service_count: u64,
    pub error_count: u64,
    pub root_service: String,
    pub root_span: String,
}

/// 单个 span（深度优先顺序中的一项）。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SpanNode {
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub service_name: String,
    pub span_name: String,
    pub span_kind: String,
    pub status_code: String,
    pub status_message: String,
    /// 开始时间（Unix 纳秒）。
    pub start_ns: i64,
    pub end_ns: i64,
    pub duration_ns: i64,
    /// 扣除直接子 span 覆盖并集后的自身净耗时（纳秒）。
    pub self_duration_ns: i64,
    /// 跨服务 CLIENT span 到下游 SERVER span 的去程传输耗时（纳秒）。
    pub transit_req_ns: Option<i64>,
    /// 下游 SERVER span 结束回到跨服务 CLIENT span 的回程传输耗时（纳秒）。
    pub transit_resp_ns: Option<i64>,
    /// 树深度（根为 0）。
    pub depth: usize,
    pub child_count: usize,
    /// 是否在关键路径上。
    pub critical: bool,
    pub error: bool,
    pub attributes: BTreeMap<String, Value>,
    pub resource: BTreeMap<String, Value>,
    pub events: Value,
    pub links: Value,
}

/// 链接到本 trace 的其他 trace span（计费 worker 批次等）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LinkedSpan {
    pub trace_id: String,
    pub span_id: String,
    pub service_name: String,
    pub span_name: String,
    /// 被链接的本 trace span。
    pub linked_span_id: String,
}

/// trace 详情。
#[derive(Debug, Clone, Serialize)]
pub struct TraceDetail {
    pub trace_id: String,
    pub start_ns: i64,
    pub end_ns: i64,
    pub duration_ms: f64,
    /// 纯上游网络往返耗时（纳秒，合并同 trace 内 `upstream_wire*` 区间）。
    pub upstream_wire_ns: Option<i64>,
    /// 平台自身总开销（纳秒，`trace 总耗时 - upstream_wire_ns`）。
    pub platform_overhead_ns: Option<i64>,
    pub services: Vec<String>,
    pub critical_path: Vec<String>,
    pub spans: Vec<SpanNode>,
    pub linked_from: Vec<LinkedSpan>,
}

/// 依赖边类别。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// 服务间 RPC / HTTP（父子 span 跨服务）。
    Rpc,
    /// 存储依赖（CLIENT span：Redis / PostgreSQL）。
    Storage,
    /// bypass → 上游供应商。
    Upstream,
}

/// 服务依赖边。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DependencyEdge {
    pub source: String,
    pub target: String,
    pub kind: EdgeKind,
    pub calls: u64,
    pub errors: u64,
    pub p99_ms: f64,
}

/// 时间窗内出现过的服务（任意 span 的 `service_name`）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TraceServiceCount {
    pub service_name: String,
    pub span_count: u64,
}

/// 依赖图。
#[derive(Debug, Clone, Serialize)]
pub struct DependencyGraph {
    pub start: i64,
    pub end: i64,
    pub nodes: Vec<String>,
    pub edges: Vec<DependencyEdge>,
}

// ---------------------------------------------------------------------------
// ClickHouse RowBinary wire structs
// ---------------------------------------------------------------------------

#[derive(Debug, clickhouse::Row, Deserialize)]
struct Stage1Row {
    trace_id: String,
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
struct Stage2SpanRow {
    trace_id: String,
    span_id: String,
    parent_span_id: String,
    service_name: String,
    span_name: String,
    status_code: String,
    start_ns: i64,
    end_ns: i64,
    duration_ns: i64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct TraceAggRow {
    trace_id: String,
    start_ns: i64,
    duration_ns: i64,
    span_count: u64,
    service_count: u64,
    error_count: u64,
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
struct SkeletonRow {
    trace_id: String,
    span_id: String,
    parent_span_id: String,
    service_name: String,
    span_name: String,
    start_ns: i64,
    duration_ns: i64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct TraceIdTsRow {
    cnt: u64,
    min_s: i64,
    max_s: i64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct SpanDetailRow {
    span_id: String,
    parent_span_id: String,
    service_name: String,
    span_name: String,
    span_kind: String,
    status_code: String,
    status_message: String,
    start_ns: i64,
    end_ns: i64,
    #[allow(dead_code)]
    duration_ns: i64,
    http_path: String,
    supplier_code: String,
    span_attributes: Vec<(String, String)>,
    resource_attributes: Vec<(String, String)>,
    events_json: String,
    links_json: String,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct LinkedSpanRow {
    trace_id: String,
    span_id: String,
    service_name: String,
    span_name: String,
    links_json: String,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct ServiceCountRow {
    service_name: String,
    span_count: u64,
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
struct EdgeAggRow {
    source: String,
    target: String,
    calls: u64,
    errors: u64,
    p99_ns: f64,
}

// ---------------------------------------------------------------------------
// Parameterized SQL builders
// ---------------------------------------------------------------------------

const DURATION_EXPR: &str =
    "toInt64(toUnixTimestamp64Nano(max(timestamp_end)) - toUnixTimestamp64Nano(min(timestamp)))";

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn push_ids(binds: &mut Vec<BoundValue>, ids: &[String]) {
    for id in ids {
        binds.push(BoundValue::Str(id.clone()));
    }
}

/// 快路径 Stage 1：查 `otel_traces_entry` 命中 `(service_name, span_name, toUnixTimestamp(timestamp))` 主排序键前缀。
#[must_use]
pub fn build_fast_stage1_bound(f: &TraceSearchFilter, limit: u64, offset: u64) -> BoundCond {
    let mut binds = vec![BoundValue::I64(f.start), BoundValue::I64(f.end)];
    let extra = if f.exclude_internal {
        "AND service_name = 'mazbri-gateway' \
         AND span_name = 'request' \
         AND NOT startsWith(http_path, '/api/v1/mgmt/') \
         AND http_path NOT IN ('/health', '/ready', '/metrics', '/nodes/heartbeat')"
    } else if f.service.as_deref() == Some("mazbri-gateway") {
        "AND service_name = 'mazbri-gateway' AND span_name = 'request'"
    } else {
        "AND (span_name = 'request' OR startsWith(span_name, 'billing.'))"
    };
    binds.push(BoundValue::U64(limit));
    binds.push(BoundValue::U64(offset));
    let sql = format!(
        "SELECT trace_id \
         FROM {TRACE_ENTRY_TABLE} \
         WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
           {extra} \
         ORDER BY timestamp DESC, trace_id DESC \
         LIMIT ? OFFSET ?"
    );
    BoundCond::with_binds(sql, binds)
}

/// 快路径 Stage 2 前置定位：通过 `(day, trace_id)` 索引表收缩本页候选 `trace_id` 的真实时间包络。
#[must_use]
pub fn build_stage2_trace_id_ts_bound(ids: &[String], start: i64, end: i64) -> BoundCond {
    let mut binds = vec![BoundValue::I64(start), BoundValue::I64(end)];
    push_ids(&mut binds, ids);
    let sql = format!(
        "SELECT count() AS cnt, \
                toInt64(toUnixTimestamp(min(start))) AS min_s, \
                toInt64(toUnixTimestamp(max(end))) AS max_s \
         FROM {TRACE_ID_TS_TABLE} \
         WHERE day >= toDate(toDateTime(?, 'UTC')) \
           AND day <= toDate(toDateTime(?, 'UTC')) \
           AND trace_id IN ({})",
        placeholders(ids.len()),
    );
    BoundCond::with_binds(sql, binds)
}

/// 快路径 Stage 2 合并单查询：在精准窄窗内一次性拉取本页候选 `trace_id` 的全部 span 摘要字段。
#[must_use]
pub fn build_stage2_spans_bound(ids: &[String], start: i64, end: i64) -> BoundCond {
    let mut binds = vec![BoundValue::I64(start), BoundValue::I64(end)];
    push_ids(&mut binds, ids);
    let sql = format!(
        "SELECT trace_id, span_id, parent_span_id, service_name, span_name, status_code, \
                toUnixTimestamp64Nano(timestamp) AS start_ns, \
                toUnixTimestamp64Nano(timestamp_end) AS end_ns, \
                duration_ns \
         FROM {TRACE_TABLE} \
         WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
           AND trace_id IN ({})",
        placeholders(ids.len()),
    );
    BoundCond::with_binds(sql, binds)
}

fn progressive_stage1_starts(start: i64, end: i64, offset: u64, fetch_limit: u64) -> Vec<i64> {
    if end - start <= 60 || offset.saturating_add(fetch_limit) > 500 {
        return vec![start];
    }
    let mut starts = Vec::with_capacity(4);
    for tail in [15_i64, 120, 600] {
        let candidate = start.max(end.saturating_sub(tail));
        if starts.last().copied() != Some(candidate) {
            starts.push(candidate);
        }
    }
    if starts.last().copied() != Some(start) {
        starts.push(start);
    }
    starts
}

fn search_where_and_having(f: &TraceSearchFilter) -> (String, String, Vec<BoundValue>) {
    let mut conds =
        vec!["timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC')".to_string()];
    let mut binds = vec![BoundValue::I64(f.start), BoundValue::I64(f.end)];

    if let Some(ids) = &f.trace_ids {
        conds.push(format!("trace_id IN ({})", placeholders(ids.len())));
        push_ids(&mut binds, ids);
    }
    if let Some(service) = &f.service {
        conds.push(format!(
            "trace_id IN (\
             SELECT trace_id FROM {TRACE_TABLE} \
             WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
               AND service_name = ?\
             )"
        ));
        binds.push(BoundValue::I64(f.start));
        binds.push(BoundValue::I64(f.end));
        binds.push(BoundValue::Str(service.clone()));
    }
    if f.errors_only {
        conds.push(format!(
            "trace_id IN (\
             SELECT DISTINCT trace_id FROM {TRACE_TABLE} \
             WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
               AND status_code = '{STATUS_ERROR}'\
             )"
        ));
        binds.push(BoundValue::I64(f.start));
        binds.push(BoundValue::I64(f.end));
    }

    let mut having = Vec::new();
    if f.exclude_internal {
        having.push(
            "countIf(\
                 (service_name IN ('mazbri-mgmt', 'mazbri-cert') AND span_name = 'request') \
                 OR startsWith(span_name, 'billing.') \
                 OR (span_name = 'post_response' AND parent_span_id IN ('', '0000000000000000')) \
                 OR startsWith(http_path, '/api/v1/mgmt/') \
                 OR http_path IN ('/health', '/ready', '/metrics', '/nodes/heartbeat')\
             ) = 0"
                .to_string(),
        );
    }
    if let Some(min) = f.min_duration_ms {
        having.push(format!("{DURATION_EXPR} >= ?"));
        let ns = i64::try_from(min.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        binds.push(BoundValue::I64(ns));
    }
    if let Some(max) = f.max_duration_ms {
        having.push(format!("{DURATION_EXPR} <= ?"));
        let ns = i64::try_from(max.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        binds.push(BoundValue::I64(ns));
    }
    if f.errors_only {
        having.push(format!("countIf(status_code = '{STATUS_ERROR}') > 0"));
    }
    let having_sql = if having.is_empty() {
        String::new()
    } else {
        format!(" HAVING {}", having.join(" AND "))
    };
    (conds.join(" AND "), having_sql, binds)
}

/// 受限窗口全量聚合：匹配 trace 总数。
#[must_use]
pub fn build_search_count_bound(f: &TraceSearchFilter) -> BoundCond {
    let (conds, having, binds) = search_where_and_having(f);
    let sql = format!(
        "SELECT count() AS total FROM \
         (SELECT trace_id FROM {TRACE_TABLE} WHERE {conds} GROUP BY trace_id{having}) \
         AS matched_traces"
    );
    BoundCond::with_binds(sql, binds)
}

/// 受限窗口全量聚合：按开始时间或耗时倒序分页。
#[must_use]
pub fn build_search_bound(f: &TraceSearchFilter) -> BoundCond {
    let (conds, having, mut binds) = search_where_and_having(f);
    let order = if f.min_duration_ms.is_some() {
        "duration_ns DESC"
    } else {
        "start_ns DESC"
    };
    let page = f.page.max(1);
    let page_size = f.page_size.clamp(1, MAX_SEARCH_PAGE_SIZE);
    let offset = u64::from(page - 1) * u64::from(page_size);
    binds.push(BoundValue::U64(u64::from(page_size)));
    binds.push(BoundValue::U64(offset));
    let sql = format!(
        "SELECT \
             trace_id, \
             toUnixTimestamp64Nano(min(timestamp)) AS start_ns, \
             {DURATION_EXPR} AS duration_ns, \
             count() AS span_count, \
             uniqExact(service_name) AS service_count, \
             countIf(status_code = '{STATUS_ERROR}') AS error_count \
         FROM {TRACE_TABLE} \
         WHERE {conds} \
         GROUP BY trace_id{having} \
         ORDER BY {order} \
         LIMIT ? OFFSET ?"
    );
    BoundCond::with_binds(sql, binds)
}

/// 检索结果所需的 span 骨架（用于确定根 span）。
#[must_use]
pub fn build_skeleton_bound(trace_ids: &[String], start: i64, end: i64) -> BoundCond {
    let mut binds = vec![BoundValue::I64(start), BoundValue::I64(end)];
    push_ids(&mut binds, trace_ids);
    let sql = format!(
        "SELECT trace_id, span_id, parent_span_id, service_name, span_name, \
                toUnixTimestamp64Nano(timestamp) AS start_ns, duration_ns \
         FROM {TRACE_TABLE} \
         WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
           AND trace_id IN ({})",
        placeholders(trace_ids.len()),
    );
    BoundCond::with_binds(sql, binds)
}

/// 索引表定位单个 `trace_id` 的时间窗。
#[must_use]
pub fn build_trace_id_ts_bound(trace_id: &str) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT count() AS cnt, \
                    toInt64(toUnixTimestamp(min(start))) AS min_s, \
                    toInt64(toUnixTimestamp(max(end))) AS max_s \
             FROM {TRACE_ID_TS_TABLE} \
             WHERE trace_id = ?"
        ),
        vec![BoundValue::Str(trace_id.to_string())],
    )
}

/// 单 trace 全量 span（带精确分区裁剪窗口）。
#[must_use]
pub fn build_detail_bound(trace_id: &str, min_s: i64, max_s: i64) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT \
                 span_id, parent_span_id, service_name, span_name, span_kind, \
                 status_code, status_message, \
                 toUnixTimestamp64Nano(timestamp) AS start_ns, \
                 toUnixTimestamp64Nano(timestamp_end) AS end_ns, \
                 duration_ns, http_path, supplier_code, \
                 span_attributes, resource_attributes, events_json, links_json \
             FROM {TRACE_TABLE} \
             WHERE trace_id = ? \
               AND timestamp >= toDateTime(?, 'UTC') AND timestamp <= toDateTime(?, 'UTC') \
             ORDER BY timestamp ASC \
             LIMIT {MAX_TRACE_SPANS}"
        ),
        vec![
            BoundValue::Str(trace_id.to_string()),
            BoundValue::I64(min_s),
            BoundValue::I64(max_s),
        ],
    )
}

/// 链接到本 trace 的异步任务 span（计费批处理与网关 `post_response` ，使用 `linked_trace_ids` 顶层数组 + bloom filter）。
#[must_use]
pub fn build_linked_from_bound(trace_id: &str, start_s: i64) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT trace_id, span_id, service_name, span_name, links_json \
             FROM {TRACE_TABLE} \
             WHERE service_name IN ('{BILLING_SERVICE}', 'mazbri-gateway') \
               AND timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
               AND has(linked_trace_ids, ?) \
             LIMIT 50"
        ),
        vec![
            BoundValue::I64(start_s.saturating_sub(60).max(0)),
            BoundValue::I64(start_s.saturating_add(BILLING_LINK_WINDOW_SECS)),
            BoundValue::Str(trace_id.to_string()),
        ],
    )
}

/// 服务下拉列表探测窗口上限（秒）：限制扫描量，避免 1h+ 全采扫描上亿 span 耗时 10s+。
const SERVICE_LIST_MAX_PROBE_SECS: i64 = 300;

/// 时间窗内出现过的服务名（按 span 数降序；探测窗封顶最近 5 分钟防全表扫上亿 span）。
#[must_use]
pub fn build_services_bound(start: i64, end: i64) -> BoundCond {
    let probe_start = start.max(end.saturating_sub(SERVICE_LIST_MAX_PROBE_SECS));
    BoundCond::with_binds(
        format!(
            "SELECT service_name, count() AS span_count \
             FROM {TRACE_TABLE} \
             WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
               AND service_name != '' \
             GROUP BY service_name \
             ORDER BY span_count DESC, service_name ASC"
        ),
        vec![BoundValue::I64(probe_start), BoundValue::I64(end)],
    )
}

/// 跨服务父子 span RPC 边。
#[must_use]
pub fn build_rpc_edges_bound(start: i64, end: i64) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT p.service_name AS source, c.service_name AS target, \
                    count() AS calls, \
                    countIf(c.status_code = '{STATUS_ERROR}') AS errors, \
                    toFloat64(quantileTDigest(0.99)(c.duration_ns)) AS p99_ns \
             FROM {TRACE_TABLE} AS c \
             INNER JOIN {TRACE_TABLE} AS p \
                 ON c.trace_id = p.trace_id AND c.parent_span_id = p.span_id \
             WHERE c.timestamp >= toDateTime(?, 'UTC') AND c.timestamp < toDateTime(?, 'UTC') \
               AND p.timestamp >= toDateTime(?, 'UTC') AND p.timestamp < toDateTime(?, 'UTC') \
               AND p.service_name != c.service_name \
             GROUP BY source, target"
        ),
        vec![
            BoundValue::I64(start),
            BoundValue::I64(end),
            BoundValue::I64(start),
            BoundValue::I64(end),
        ],
    )
}

/// CLIENT span 推出的存储依赖边（Redis / PostgreSQL）。
#[must_use]
pub fn build_storage_edges_bound(start: i64, end: i64) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT service_name AS source, \
                    multiIf(\
                        startsWith(span_name, 'redis.') OR startsWith(span_name, 'cache.'), 'redis', \
                        startsWith(span_name, 'db.'), 'postgres', \
                        ''\
                    ) AS target, \
                    count() AS calls, \
                    countIf(status_code = '{STATUS_ERROR}') AS errors, \
                    toFloat64(quantileTDigest(0.99)(duration_ns)) AS p99_ns \
             FROM {TRACE_TABLE} \
             WHERE timestamp >= toDateTime(?, 'UTC') AND timestamp < toDateTime(?, 'UTC') \
               AND span_kind = 'SPAN_KIND_CLIENT' \
               AND (startsWith(span_name, 'redis.') OR startsWith(span_name, 'cache.') OR startsWith(span_name, 'db.')) \
             GROUP BY source, target"
        ),
        vec![BoundValue::I64(start), BoundValue::I64(end)],
    )
}

/// bypass → 上游供应商边：直接过滤顶层列 `p.supplier_code`。
#[must_use]
pub fn build_upstream_edges_bound(start: i64, end: i64) -> BoundCond {
    BoundCond::with_binds(
        format!(
            "SELECT c.service_name AS source, p.supplier_code AS target, \
                    count() AS calls, \
                    countIf(p.status_code = '{STATUS_ERROR}' OR c.status_code = '{STATUS_ERROR}') AS errors, \
                    toFloat64(quantileTDigest(0.99)(c.duration_ns)) AS p99_ns \
             FROM {TRACE_TABLE} AS c \
             INNER JOIN {TRACE_TABLE} AS p \
                 ON c.trace_id = p.trace_id AND c.parent_span_id = p.span_id \
             WHERE c.timestamp >= toDateTime(?, 'UTC') AND c.timestamp < toDateTime(?, 'UTC') \
               AND p.timestamp >= toDateTime(?, 'UTC') AND p.timestamp < toDateTime(?, 'UTC') \
               AND p.span_name = 'upstream.attempt' \
               AND p.supplier_code != '' \
               AND p.service_name != c.service_name \
             GROUP BY source, target"
        ),
        vec![
            BoundValue::I64(start),
            BoundValue::I64(end),
            BoundValue::I64(start),
            BoundValue::I64(end),
        ],
    )
}

// ---------------------------------------------------------------------------
// Pure domain transformations & tree computation
// ---------------------------------------------------------------------------

/// 有限且落在 i64 范围内的浮点取整。
fn f64_to_i64(v: f64) -> Option<i64> {
    if !v.is_finite() {
        return None;
    }
    let rounded = v.round();
    format!("{rounded:.0}").parse().ok()
}

fn ns_to_ms(ns: i64) -> f64 {
    let whole = ns / 1_000_000;
    let frac = ns % 1_000_000;
    let whole = whole.to_string().parse::<f64>().unwrap_or(0.0);
    let frac = frac.to_string().parse::<f64>().unwrap_or(0.0);
    whole + frac / 1_000_000.0
}

fn non_empty(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// 骨架行中每个 trace 的根 span（父 span 不在本 trace 内；多个时取最早开始、其次最长）。
fn pick_roots(rows: &[SkeletonRow]) -> HashMap<String, (String, String)> {
    let mut by_trace: HashMap<&str, Vec<&SkeletonRow>> = HashMap::new();
    for row in rows {
        by_trace.entry(row.trace_id.as_str()).or_default().push(row);
    }
    by_trace
        .into_iter()
        .filter_map(|(trace_id, spans)| {
            let ids: HashSet<&str> = spans.iter().map(|r| r.span_id.as_str()).collect();
            let root = spans
                .iter()
                .filter(|r| r.parent_span_id.is_empty() || !ids.contains(r.parent_span_id.as_str()))
                .min_by_key(|r| (r.start_ns, std::cmp::Reverse(r.duration_ns)))?;
            Some((
                trace_id.to_string(),
                (root.service_name.clone(), root.span_name.clone()),
            ))
        })
        .collect()
}

fn summaries_from_stage2_spans(rows: &[Stage2SpanRow]) -> Vec<TraceSummary> {
    let mut by_trace: HashMap<&str, Vec<&Stage2SpanRow>> = HashMap::new();
    for row in rows {
        by_trace.entry(row.trace_id.as_str()).or_default().push(row);
    }
    let mut out = Vec::with_capacity(by_trace.len());
    for (trace_id, spans) in by_trace {
        let mut min_start_ns = i64::MAX;
        let mut max_end_ns = i64::MIN;
        let mut error_count = 0u64;
        let mut services: HashSet<&str> = HashSet::new();
        let mut span_ids: HashSet<&str> = HashSet::with_capacity(spans.len());
        for s in &spans {
            min_start_ns = min_start_ns.min(s.start_ns);
            max_end_ns = max_end_ns.max(s.end_ns);
            if s.status_code == STATUS_ERROR {
                error_count += 1;
            }
            services.insert(s.service_name.as_str());
            span_ids.insert(s.span_id.as_str());
        }
        let duration_ns = max_end_ns.saturating_sub(min_start_ns).max(0);
        let root = spans
            .iter()
            .filter(|r| {
                r.parent_span_id.is_empty() || !span_ids.contains(r.parent_span_id.as_str())
            })
            .min_by_key(|r| (r.start_ns, std::cmp::Reverse(r.duration_ns)));
        let (root_service, root_span) = root.map_or_else(
            || (String::new(), String::new()),
            |r| (r.service_name.clone(), r.span_name.clone()),
        );
        out.push(TraceSummary {
            start_ms: ns_to_ms(min_start_ns),
            duration_ms: ns_to_ms(duration_ns),
            span_count: u64::try_from(spans.len()).unwrap_or(0),
            service_count: u64::try_from(services.len()).unwrap_or(0),
            error_count,
            trace_id: trace_id.to_string(),
            root_service,
            root_span,
        });
    }
    out
}

fn summaries_from_rows(
    rows: &[TraceAggRow],
    roots: &HashMap<String, (String, String)>,
) -> Vec<TraceSummary> {
    rows.iter()
        .map(|row| {
            let (root_service, root_span) = roots.get(&row.trace_id).cloned().unwrap_or_default();
            TraceSummary {
                start_ms: ns_to_ms(row.start_ns),
                duration_ms: ns_to_ms(row.duration_ns.max(0)),
                span_count: row.span_count,
                service_count: row.service_count,
                error_count: row.error_count,
                trace_id: row.trace_id.clone(),
                root_service,
                root_span,
            }
        })
        .collect()
}

fn parse_json_array(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Array(Vec::new());
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| Value::Array(Vec::new()))
}

fn attrs_to_map(pairs: Vec<(String, String)>) -> BTreeMap<String, Value> {
    pairs
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect()
}

fn spans_from_rows(rows: Vec<SpanDetailRow>) -> Vec<SpanNode> {
    rows.into_iter()
        .map(|row| {
            let start_ns = row.start_ns;
            let end_ns = row.end_ns.max(start_ns);
            let error = row.status_code == STATUS_ERROR;
            let mut attributes = attrs_to_map(row.span_attributes);
            if !row.http_path.is_empty() {
                attributes
                    .entry("path".to_string())
                    .or_insert_with(|| Value::String(row.http_path));
            }
            if !row.supplier_code.is_empty() {
                attributes
                    .entry("supplier_code".to_string())
                    .or_insert_with(|| Value::String(row.supplier_code));
            }
            SpanNode {
                span_id: row.span_id,
                parent_span_id: non_empty(row.parent_span_id),
                service_name: row.service_name,
                span_name: row.span_name,
                span_kind: row.span_kind,
                error,
                status_code: row.status_code,
                status_message: row.status_message,
                start_ns,
                end_ns,
                duration_ns: end_ns - start_ns,
                self_duration_ns: end_ns - start_ns,
                transit_req_ns: None,
                transit_resp_ns: None,
                depth: 0,
                child_count: 0,
                critical: false,
                attributes,
                resource: attrs_to_map(row.resource_attributes),
                events: parse_json_array(&row.events_json),
                links: parse_json_array(&row.links_json),
            }
        })
        .collect()
}

/// 子 span 覆盖父 span 时长的百分比达到该值且自身无子 span 时视为汇总 span
/// （如 gateway 的 `platform_summary`），不参与关键路径。
const SUMMARY_COVERAGE_PERCENT: i128 = 95;
/// 同级存在多个子 span 时，纯本地非错误叶子低于父 span 时长该百分比视为微秒级噪点，不参与关键路径。
const MIN_LOCAL_LEAF_PERCENT: i128 = 5;

fn is_local_micro_leaf(
    span: &SpanNode,
    child_count: usize,
    parent_ns: i64,
    sibling_count: usize,
) -> bool {
    sibling_count > 1
        && child_count == 0
        && span.span_kind != "SPAN_KIND_CLIENT"
        && !span.error
        && i128::from(span.duration_ns) * 100 < i128::from(parent_ns) * MIN_LOCAL_LEAF_PERCENT
}

fn is_overflowing_same_service_tail(parent: &SpanNode, child: &SpanNode) -> bool {
    child.span_name == "post_response"
        || (child.service_name == parent.service_name
            && child.span_kind != "SPAN_KIND_CLIENT"
            && child.end_ns > parent.end_ns.saturating_add(CONTAINMENT_SLACK_NS))
}

/// 关键路径：自 `idx` 起，从结束时刻向前回溯，每次取在游标之前结束最晚的子 span
/// 并递归，游标移到其开始时刻；子 span 之间的串行等待因此都落在路径上。
fn critical_path(
    spans: &[SpanNode],
    children: &HashMap<String, Vec<usize>>,
    idx: usize,
    out: &mut Vec<String>,
) {
    out.push(spans[idx].span_id.clone());
    let Some(list) = children.get(&spans[idx].span_id) else {
        return;
    };
    let parent = &spans[idx];
    let child_count = |i: usize| children.get(&spans[i].span_id).map_or(0, Vec::len);
    let parent_ns = parent.duration_ns.max(1);
    let candidates: Vec<usize> = list
        .iter()
        .copied()
        .filter(|&i| {
            let s = &spans[i];
            if is_overflowing_same_service_tail(parent, s) {
                return false;
            }
            let cc = child_count(i);
            if is_local_micro_leaf(s, cc, parent_ns, list.len()) {
                return false;
            }
            let covered = i128::from(s.duration_ns) * 100;
            list.len() == 1
                || cc > 0
                || s.span_kind == "SPAN_KIND_CLIENT"
                || s.error
                || covered < i128::from(parent_ns) * SUMMARY_COVERAGE_PERCENT
        })
        .collect();
    let mut cursor = candidates
        .iter()
        .map(|&i| spans[i].end_ns)
        .max()
        .unwrap_or(parent.end_ns)
        .max(parent.end_ns);
    let mut used: HashSet<usize> = HashSet::new();
    loop {
        let pick = candidates
            .iter()
            .copied()
            .filter(|i| !used.contains(i) && spans[*i].end_ns <= cursor)
            .max_by(|a, b| {
                spans[*a]
                    .end_ns
                    .cmp(&spans[*b].end_ns)
                    .then(spans[*b].start_ns.cmp(&spans[*a].start_ns))
            });
        let Some(pick) = pick else {
            break;
        };
        used.insert(pick);
        let len_before = out.len();
        critical_path(spans, children, pick, out);
        let pick_is_container = child_count(pick) > 0;
        if pick_is_container
            && out.len() == len_before + 1
            && list.len() > 1
            && spans[pick].span_kind != "SPAN_KIND_CLIENT"
            && !spans[pick].error
            && i128::from(spans[pick].duration_ns) * 100
                < i128::from(parent_ns) * MIN_LOCAL_LEAF_PERCENT
        {
            out.truncate(len_before);
        }
        if !pick_is_container {
            let inner = candidates
                .iter()
                .copied()
                .filter(|&i| {
                    i != pick
                        && !used.contains(&i)
                        && spans[i].start_ns >= spans[pick].start_ns
                        && spans[i].end_ns <= spans[pick].end_ns
                        && (child_count(i) > 0 || spans[i].span_kind == "SPAN_KIND_CLIENT")
                })
                .max_by_key(|&i| spans[i].end_ns);
            if let Some(inner) = inner {
                used.insert(inner);
                critical_path(spans, children, inner, out);
            }
        }
        cursor = spans[pick].start_ns;
    }
}

/// 历史平铺阶段 Span 时间包含容差（25 µs，容忍 `Instant` 与 `SystemTime` 换算抖动）。
const CONTAINMENT_SLACK_NS: i64 = 25_000;

fn stage_container_rank(span_name: &str) -> Option<u8> {
    match span_name {
        "request_prepare" | "upstream" => Some(1),
        "auth"
        | "ratelimit"
        | "ratelimit_inner"
        | "check_channel_rate_limit"
        | "transport"
        | "balance_check"
        | "idempotency"
        | "response_cache"
        | "route_match"
        | "billing.enqueue" => Some(2),
        "product_detail_lookup" | "upstream.attempt" => Some(3),
        _ => None,
    }
}

fn is_leaf_dependency_span(s: &SpanNode) -> bool {
    (s.span_kind == "SPAN_KIND_CLIENT" && s.span_name != "upstream.attempt")
        || s.span_name.starts_with("redis.")
        || s.span_name.starts_with("db.")
        || s.span_name.starts_with("cache.")
}

fn can_nest_inside(container_name: &str, inner: &SpanNode) -> bool {
    let inner_name = inner.span_name.as_str();
    if container_name == inner_name {
        return false;
    }
    match container_name {
        "request_prepare" => {
            matches!(
                inner_name,
                "transport"
                    | "ratelimit_inner"
                    | "balance_check"
                    | "product_detail_lookup"
                    | "idempotency"
            ) || is_leaf_dependency_span(inner)
        }
        "upstream" => {
            matches!(inner_name, "response_cache" | "upstream.attempt")
                || is_leaf_dependency_span(inner)
        }
        "balance_check" => inner_name == "product_detail_lookup" || is_leaf_dependency_span(inner),
        "auth"
        | "ratelimit"
        | "ratelimit_inner"
        | "transport"
        | "product_detail_lookup"
        | "idempotency"
        | "response_cache"
        | "route_match"
        | "billing.enqueue" => is_leaf_dependency_span(inner),
        _ => false,
    }
}

fn normalize_legacy_flat_siblings(spans: &mut [SpanNode]) {
    let orig_parents: Vec<Option<String>> =
        spans.iter().map(|s| s.parent_span_id.clone()).collect();
    let mut reparented: Vec<Option<String>> = vec![None; spans.len()];

    for s_idx in 0..spans.len() {
        if orig_parents[s_idx].is_none() {
            continue;
        }
        let inner = &spans[s_idx];
        let inner_rank = stage_container_rank(&inner.span_name).unwrap_or(u8::MAX);
        let best = (0..spans.len())
            .filter_map(|c_idx| {
                if c_idx == s_idx || orig_parents[c_idx] != orig_parents[s_idx] {
                    return None;
                }
                let container = &spans[c_idx];
                if container.service_name != inner.service_name {
                    return None;
                }
                let c_rank = stage_container_rank(&container.span_name)?;
                if !can_nest_inside(&container.span_name, inner) {
                    return None;
                }
                let within_window = inner.start_ns
                    >= container.start_ns.saturating_sub(CONTAINMENT_SLACK_NS)
                    && inner.end_ns <= container.end_ns.saturating_add(CONTAINMENT_SLACK_NS);
                let strictly_outer =
                    container.duration_ns > inner.duration_ns || c_rank < inner_rank;
                (within_window && strictly_outer).then_some((c_idx, c_rank))
            })
            .max_by_key(|&(c_idx, c_rank)| {
                (
                    c_rank,
                    std::cmp::Reverse(spans[c_idx].duration_ns),
                    std::cmp::Reverse(spans[c_idx].start_ns),
                )
            });
        if let Some((best_idx, _)) = best {
            reparented[s_idx] = Some(spans[best_idx].span_id.clone());
        }
    }

    for (span, next_parent) in spans.iter_mut().zip(reparented) {
        if let Some(p) = next_parent {
            span.parent_span_id = Some(p);
        }
    }
}

fn merged_interval_len(intervals: &mut [(i64, i64)]) -> i64 {
    if intervals.is_empty() {
        return 0;
    }
    intervals.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let (mut cur_s, mut cur_e) = intervals[0];
    let mut total: i64 = 0;
    for &(s, e) in &intervals[1..] {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e.saturating_sub(cur_s));
            cur_s = s;
            cur_e = e;
        }
    }
    total.saturating_add(cur_e.saturating_sub(cur_s))
}

fn compute_self_and_transit(
    span: &SpanNode,
    child_indices: &[usize],
    spans: &[SpanNode],
) -> (i64, Option<i64>, Option<i64>) {
    if child_indices.is_empty() {
        return (span.duration_ns.max(0), None, None);
    }
    let mut intervals: Vec<(i64, i64)> = child_indices
        .iter()
        .filter_map(|&ci| {
            let c = &spans[ci];
            let s = c.start_ns.clamp(span.start_ns, span.end_ns);
            let e = c.end_ns.clamp(span.start_ns, span.end_ns);
            (e > s).then_some((s, e))
        })
        .collect();
    let covered = merged_interval_len(&mut intervals);
    let self_ns = span.duration_ns.saturating_sub(covered).max(0);

    let (transit_req, transit_resp) = if span.span_kind == "SPAN_KIND_CLIENT" {
        let remote_servers: Vec<&SpanNode> = child_indices
            .iter()
            .map(|&ci| &spans[ci])
            .filter(|c| c.service_name != span.service_name && c.span_kind == "SPAN_KIND_SERVER")
            .collect();
        if let [srv] = remote_servers.as_slice() {
            if srv.start_ns >= span.start_ns && span.end_ns >= srv.end_ns {
                (
                    Some(srv.start_ns - span.start_ns),
                    Some(span.end_ns - srv.end_ns),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    (self_ns, transit_req, transit_resp)
}

fn attr_ns_from_value(val: &Value, scale_ns: f64) -> Option<i64> {
    let num = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }?;
    f64_to_i64(num * scale_ns).filter(|&ns| ns > 0)
}

/// 计算整条链路的纯上游网络耗时与平台开销。
#[must_use]
pub fn compute_wire_and_overhead(
    start_ns: i64,
    end_ns: i64,
    spans: &[SpanNode],
) -> (Option<i64>, Option<i64>) {
    let total_ns = end_ns.saturating_sub(start_ns).max(0);
    let mut wire_intervals: Vec<(i64, i64)> = spans
        .iter()
        .filter(|s| {
            matches!(
                s.span_name.as_str(),
                "upstream_wire" | "upstream_wire#retry"
            )
        })
        .filter_map(|s| {
            let st = s.start_ns.clamp(start_ns, end_ns);
            let ed = s.end_ns.clamp(start_ns, end_ns);
            (ed > st).then_some((st, ed))
        })
        .collect();

    let mut legacy_client_intervals: Vec<(i64, i64)> = spans
        .iter()
        .filter(|s| {
            s.service_name == "mazbri-bypass"
                && s.span_kind == "SPAN_KIND_CLIENT"
                && !s.span_name.starts_with("redis.")
                && !s.span_name.starts_with("db.")
                && !s.span_name.starts_with("cache.")
        })
        .filter_map(|s| {
            let st = s.start_ns.clamp(start_ns, end_ns);
            let ed = s.end_ns.clamp(start_ns, end_ns);
            (ed > st).then_some((st, ed))
        })
        .collect();

    let raw_wire = if !wire_intervals.is_empty() {
        Some(merged_interval_len(&mut wire_intervals))
    } else if !legacy_client_intervals.is_empty() {
        Some(merged_interval_len(&mut legacy_client_intervals))
    } else {
        let attempt_wire_sum: i64 = spans
            .iter()
            .filter(|s| s.span_name == "upstream.attempt")
            .filter_map(|s| {
                s.attributes
                    .get("upstream_wire_us")
                    .and_then(|v| attr_ns_from_value(v, 1_000.0))
                    .or_else(|| {
                        s.attributes
                            .get("upstream_wire_ms")
                            .and_then(|v| attr_ns_from_value(v, 1_000_000.0))
                    })
            })
            .sum();
        if attempt_wire_sum > 0 {
            Some(attempt_wire_sum)
        } else {
            spans
                .iter()
                .filter(|s| s.span_name == "request" || s.span_name == "upstream")
                .find_map(|s| {
                    s.attributes
                        .get("upstream_wire_us")
                        .and_then(|v| attr_ns_from_value(v, 1_000.0))
                        .or_else(|| {
                            s.attributes
                                .get("upstream_wire_ms")
                                .and_then(|v| attr_ns_from_value(v, 1_000_000.0))
                        })
                })
        }
    };

    let wire_ns = raw_wire.map(|w| w.clamp(0, total_ns));
    let overhead_ns = wire_ns.map(|w| total_ns.saturating_sub(w));
    (wire_ns, overhead_ns)
}

struct DerivedSpanMetrics {
    depth: usize,
    child_count: usize,
    critical: bool,
    self_ns: i64,
    transit_req_ns: Option<i64>,
    transit_resp_ns: Option<i64>,
}

/// 把 span 排成深度优先列表（兄弟按开始时间），填充深度、子数、自身净耗时、跨服传输耗时与关键路径标记；
/// 返回关键路径 span id。
#[must_use]
pub fn build_tree(spans: Vec<SpanNode>) -> (Vec<SpanNode>, Vec<String>) {
    let mut spans: Vec<SpanNode> = spans
        .into_iter()
        .filter(|s| s.span_name != "platform_summary")
        .collect();
    normalize_legacy_flat_siblings(&mut spans);

    let ids: HashSet<String> = spans.iter().map(|s| s.span_id.clone()).collect();
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for (i, span) in spans.iter().enumerate() {
        match &span.parent_span_id {
            Some(p) if ids.contains(p) && p != &span.span_id => {
                children.entry(p.clone()).or_default().push(i);
            }
            _ => roots.push(i),
        }
    }
    let by_start = |a: &usize, b: &usize| {
        spans[*a]
            .start_ns
            .cmp(&spans[*b].start_ns)
            .then(spans[*b].duration_ns.cmp(&spans[*a].duration_ns))
    };
    roots.sort_by(by_start);
    for list in children.values_mut() {
        list.sort_by(by_start);
    }

    let mut critical = Vec::new();
    if let Some(&main) = roots.first() {
        critical_path(&spans, &children, main, &mut critical);
    }
    let critical_set: HashSet<&String> = critical.iter().collect();

    let mut order: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&r| (r, 0)).collect();
    let mut seen = HashSet::new();
    while let Some((idx, depth)) = stack.pop() {
        if !seen.insert(idx) {
            continue;
        }
        order.push((idx, depth));
        if let Some(list) = children.get(&spans[idx].span_id) {
            for &c in list.iter().rev() {
                stack.push((c, depth + 1));
            }
        }
    }
    let derived: Vec<DerivedSpanMetrics> = order
        .iter()
        .map(|&(idx, depth)| {
            let child_list = children
                .get(&spans[idx].span_id)
                .map_or(&[][..], Vec::as_slice);
            let (self_ns, transit_req_ns, transit_resp_ns) =
                compute_self_and_transit(&spans[idx], child_list, &spans);
            DerivedSpanMetrics {
                depth,
                child_count: child_list.len(),
                critical: critical_set.contains(&spans[idx].span_id),
                self_ns,
                transit_req_ns,
                transit_resp_ns,
            }
        })
        .collect();
    let mut slots: Vec<Option<SpanNode>> = spans.into_iter().map(Some).collect();
    let ordered = order
        .iter()
        .zip(derived)
        .filter_map(|(&(idx, _), m)| {
            slots[idx].take().map(|mut s| {
                s.depth = m.depth;
                s.child_count = m.child_count;
                s.critical = m.critical;
                s.self_duration_ns = m.self_ns;
                s.transit_req_ns = m.transit_req_ns;
                s.transit_resp_ns = m.transit_resp_ns;
                s
            })
        })
        .collect();
    (ordered, critical)
}

fn linked_from_rows(rows: &[LinkedSpanRow], trace_id: &str) -> Vec<LinkedSpan> {
    let mut out = Vec::new();
    for row in rows {
        let links = parse_json_array(&row.links_json);
        for link in links.as_array().into_iter().flatten() {
            if link.get("trace_id").and_then(Value::as_str) != Some(trace_id) {
                continue;
            }
            out.push(LinkedSpan {
                trace_id: row.trace_id.clone(),
                span_id: row.span_id.clone(),
                service_name: row.service_name.clone(),
                span_name: row.span_name.clone(),
                linked_span_id: link
                    .get("span_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    out
}

fn edges_from_rows(
    rows: &[EdgeAggRow],
    kind: EdgeKind,
    target_of: impl Fn(&EdgeAggRow) -> Option<String>,
) -> Vec<DependencyEdge> {
    rows.iter()
        .filter_map(|row| {
            let target = target_of(row)?;
            let p99_ms = if row.p99_ns.is_finite() {
                (row.p99_ns / 1_000_000.0).max(0.0)
            } else {
                0.0
            };
            Some(DependencyEdge {
                source: row.source.clone(),
                target,
                kind,
                calls: row.calls,
                errors: row.errors,
                p99_ms,
            })
        })
        .collect()
}

/// 合并三类边并生成节点表（按类别、调用量排序）。
fn assemble_graph(
    start: i64,
    end: i64,
    rpc: &[EdgeAggRow],
    storage: &[EdgeAggRow],
    upstream: &[EdgeAggRow],
) -> DependencyGraph {
    let mut edges = edges_from_rows(rpc, EdgeKind::Rpc, |r| non_empty(r.target.clone()));
    edges.extend(edges_from_rows(storage, EdgeKind::Storage, |r| {
        non_empty(r.target.clone())
    }));
    edges.extend(edges_from_rows(upstream, EdgeKind::Upstream, |r| {
        Some(if r.target.is_empty() {
            "upstream".to_string()
        } else {
            format!("upstream:{}", r.target)
        })
    }));
    edges.retain(|e| !e.source.is_empty());
    edges.sort_by(|a, b| a.kind.cmp(&b.kind).then(b.calls.cmp(&a.calls)));
    let mut nodes: Vec<String> = edges
        .iter()
        .flat_map(|e| [e.source.clone(), e.target.clone()])
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    nodes.sort();
    DependencyGraph {
        start,
        end,
        nodes,
        edges,
    }
}

fn map_cache_err(e: impl std::fmt::Display) -> AnalyticsError {
    let msg = e.to_string();
    if msg.contains("超时") || msg.contains("timed out") {
        AnalyticsError::QueryTimeout(msg)
    } else {
        AnalyticsError::ClickHouse(msg)
    }
}

// ---------------------------------------------------------------------------
// ClickHouseClient methods
// ---------------------------------------------------------------------------

impl ClickHouseClient {
    /// trace 检索（默认走入口 span 两阶段快路径；带跨子 span 过滤时走全窗聚合）。
    ///
    async fn search_traces_fast_path(
        &self,
        filter: &TraceSearchFilter,
        page: u32,
        page_size: u32,
    ) -> Result<TraceSearchPage> {
        let offset = u64::from(page - 1) * u64::from(page_size);
        let fetch_limit = u64::from(page_size) + 1;
        let probe_starts = progressive_stage1_starts(filter.start, filter.end, offset, fetch_limit);
        let mut candidate_rows = Vec::new();
        for w_start in probe_starts {
            let mut probe_filter = filter.clone();
            probe_filter.start = w_start;
            let stage1 = build_fast_stage1_bound(&probe_filter, fetch_limit, offset);
            candidate_rows = self
                .execute_bound_query::<Stage1Row>(&stage1.sql, &stage1.binds)
                .await?;
            if u64::try_from(candidate_rows.len()).unwrap_or(0) >= fetch_limit
                || w_start == filter.start
            {
                break;
            }
        }
        if candidate_rows.is_empty() {
            return Ok(TraceSearchPage {
                total: offset,
                has_more: false,
                page,
                page_size,
                traces: Vec::new(),
            });
        }
        let page_size_usize = usize::try_from(page_size).unwrap_or(MAX_SEARCH_PAGE_SIZE as usize);
        let has_more = candidate_rows.len() > page_size_usize;
        let mut ids: Vec<String> = Vec::with_capacity(page_size_usize);
        for row in candidate_rows.into_iter().take(page_size_usize) {
            if !row.trace_id.is_empty() && !ids.contains(&row.trace_id) {
                ids.push(row.trace_id);
            }
        }
        if ids.is_empty() {
            return Ok(TraceSearchPage {
                total: offset,
                has_more: false,
                page,
                page_size,
                traces: Vec::new(),
            });
        }

        let ts_q = build_stage2_trace_id_ts_bound(&ids, filter.start, filter.end);
        let ts_rows = self
            .execute_bound_query::<TraceIdTsRow>(&ts_q.sql, &ts_q.binds)
            .await?;
        let (win_start, win_end) = match ts_rows.first() {
            Some(row) if row.cnt > 0 => {
                let s = row.min_s.saturating_sub(1).max(filter.start);
                let e = row.max_s.saturating_add(2).min(filter.end);
                if s < e {
                    (s, e)
                } else {
                    (filter.start, filter.end)
                }
            }
            _ => (filter.start, filter.end),
        };

        let spans_q = build_stage2_spans_bound(&ids, win_start, win_end);
        let span_rows = self
            .execute_bound_query::<Stage2SpanRow>(&spans_q.sql, &spans_q.binds)
            .await?;
        let mut summaries = summaries_from_stage2_spans(&span_rows);
        let order_map: HashMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(idx, id)| (id.as_str(), idx))
            .collect();
        summaries.sort_by_key(|s| {
            order_map
                .get(s.trace_id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
        let count_u64 = u64::try_from(summaries.len()).unwrap_or(0);
        let total = offset + count_u64 + u64::from(has_more);
        Ok(TraceSearchPage {
            total,
            has_more,
            page,
            page_size,
            traces: summaries,
        })
    }

    /// 按过滤条件分页查询 `ClickHouse` `otel_traces` 链路摘要。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询失败或超时时返回错误。
    pub async fn search_traces(&self, filter: &TraceSearchFilter) -> Result<TraceSearchPage> {
        let page = filter.page.max(1);
        let page_size = filter.page_size.clamp(1, MAX_SEARCH_PAGE_SIZE);
        if filter.trace_ids.as_ref().is_some_and(Vec::is_empty) {
            return Ok(TraceSearchPage {
                total: 0,
                has_more: false,
                page,
                page_size,
                traces: Vec::new(),
            });
        }

        let can_fast_path = !filter.errors_only
            && filter.min_duration_ms.is_none()
            && filter.max_duration_ms.is_none()
            && filter.trace_ids.is_none()
            && (filter.service.is_none() || filter.service.as_deref() == Some("mazbri-gateway"));

        if can_fast_path {
            return self.search_traces_fast_path(filter, page, page_size).await;
        }

        let count_q = build_search_count_bound(filter);
        let search_q = build_search_bound(filter);
        let (total, rows) = tokio::try_join!(
            self.execute_count_query_inner(&count_q),
            self.execute_bound_query::<TraceAggRow>(&search_q.sql, &search_q.binds),
        )?;
        let offset = u64::from(page - 1) * u64::from(page_size);
        let rows_len_u64 = u64::try_from(rows.len()).unwrap_or(0);
        let has_more = offset + rows_len_u64 < total;
        if rows.is_empty() {
            return Ok(TraceSearchPage {
                total,
                has_more: false,
                page,
                page_size,
                traces: Vec::new(),
            });
        }
        let ids: Vec<String> = rows.iter().map(|r| r.trace_id.clone()).collect();
        let skeleton_q = build_skeleton_bound(&ids, filter.start, filter.end);
        let skeleton_rows = self
            .execute_bound_query::<SkeletonRow>(&skeleton_q.sql, &skeleton_q.binds)
            .await?;
        Ok(TraceSearchPage {
            total,
            has_more,
            page,
            page_size,
            traces: summaries_from_rows(&rows, &pick_roots(&skeleton_rows)),
        })
    }

    /// 单条 trace 详情；trace 不存在时返回 `None`。
    ///
    /// 先查 `otel_traces_trace_id_ts` 精准定位分区时间窗，再并行查主表全量 Span 与计费批处理回链。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询失败或超时时返回错误。
    pub async fn trace_detail(&self, trace_id: &str) -> Result<Option<TraceDetail>> {
        let idx_q = build_trace_id_ts_bound(trace_id);
        let idx_rows = self
            .execute_bound_query::<TraceIdTsRow>(&idx_q.sql, &idx_q.binds)
            .await?;
        let Some(bounds) = idx_rows.first().filter(|r| r.cnt > 0) else {
            return Ok(None);
        };
        let min_s = bounds.min_s.saturating_sub(INDEX_WINDOW_SLACK_SECS).max(0);
        let max_s = bounds.max_s.saturating_add(INDEX_WINDOW_SLACK_SECS);

        let detail_q = build_detail_bound(trace_id, min_s, max_s);
        let linked_q = build_linked_from_bound(trace_id, bounds.min_s);
        let (rows, linked_rows) = tokio::try_join!(
            self.execute_bound_query::<SpanDetailRow>(&detail_q.sql, &detail_q.binds),
            self.execute_bound_query::<LinkedSpanRow>(&linked_q.sql, &linked_q.binds),
        )?;
        if rows.is_empty() {
            return Ok(None);
        }
        let (spans, critical_path) = build_tree(spans_from_rows(rows));
        let start_ns = spans.iter().map(|s| s.start_ns).min().unwrap_or(0);
        let end_ns = spans.iter().map(|s| s.end_ns).max().unwrap_or(start_ns);
        let (upstream_wire_ns, platform_overhead_ns) =
            compute_wire_and_overhead(start_ns, end_ns, &spans);
        let mut services: Vec<String> = spans
            .iter()
            .map(|s| s.service_name.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        services.sort();
        Ok(Some(TraceDetail {
            trace_id: trace_id.to_string(),
            start_ns,
            end_ns,
            duration_ms: ns_to_ms(end_ns - start_ns),
            upstream_wire_ns,
            platform_overhead_ns,
            services,
            critical_path,
            spans,
            linked_from: linked_from_rows(&linked_rows, trace_id),
        }))
    }

    /// 时间窗内出现过的服务名（任意 span），含 span 计数（45s TTL、30s 时间桶单飞缓存）。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询失败或超时时返回错误。
    pub async fn list_trace_services(
        &self,
        start: i64,
        end: i64,
    ) -> Result<Vec<TraceServiceCount>> {
        let key = ((start / 30) * 30, (end / 30) * 30);
        let cached = self
            .caches
            .trace_services
            .try_get_with(key, async {
                let q = build_services_bound(start, end);
                let rows = self
                    .execute_bound_query::<ServiceCountRow>(&q.sql, &q.binds)
                    .await?;
                let list: Vec<TraceServiceCount> = rows
                    .into_iter()
                    .filter(|r| !r.service_name.is_empty())
                    .map(|r| TraceServiceCount {
                        service_name: r.service_name,
                        span_count: r.span_count,
                    })
                    .collect();
                Ok::<_, AnalyticsError>(Arc::new(list))
            })
            .await
            .map_err(map_cache_err)?;
        Ok((*cached).clone())
    }

    /// 服务依赖图（45s TTL、30s 时间桶单飞缓存）。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询失败或超时时返回错误。
    pub async fn trace_dependencies(&self, start: i64, end: i64) -> Result<DependencyGraph> {
        let key = ((start / 30) * 30, (end / 30) * 30);
        let cached = self
            .caches
            .trace_deps
            .try_get_with(key, async {
                let rpc_q = build_rpc_edges_bound(start, end);
                let storage_q = build_storage_edges_bound(start, end);
                let upstream_q = build_upstream_edges_bound(start, end);
                let (rpc, storage, upstream) = tokio::try_join!(
                    self.execute_bound_query::<EdgeAggRow>(&rpc_q.sql, &rpc_q.binds),
                    self.execute_bound_query::<EdgeAggRow>(&storage_q.sql, &storage_q.binds),
                    self.execute_bound_query::<EdgeAggRow>(&upstream_q.sql, &upstream_q.binds),
                )?;
                Ok::<_, AnalyticsError>(Arc::new(assemble_graph(
                    start, end, &rpc, &storage, &upstream,
                )))
            })
            .await
            .map_err(map_cache_err)?;
        Ok((*cached).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn span(id: &str, parent: Option<&str>, start: i64, end: i64) -> SpanNode {
        SpanNode {
            span_id: id.to_string(),
            parent_span_id: parent.map(str::to_string),
            service_name: "svc".to_string(),
            span_name: id.to_string(),
            span_kind: "SPAN_KIND_INTERNAL".to_string(),
            status_code: String::new(),
            status_message: String::new(),
            start_ns: start,
            end_ns: end,
            duration_ns: end - start,
            self_duration_ns: end - start,
            transit_req_ns: None,
            transit_resp_ns: None,
            depth: 0,
            child_count: 0,
            critical: false,
            error: false,
            attributes: BTreeMap::new(),
            resource: BTreeMap::new(),
            events: json!([]),
            links: json!([]),
        }
    }

    #[test]
    fn legacy_flat_siblings_nest_and_compute_self_and_transit() {
        let mut root = span("POST /api/v1/proxy", None, 0, 87_780_000);
        root.service_name = "mazbri-gateway".to_string();
        root.span_kind = "SPAN_KIND_SERVER".to_string();

        let mut summary = span(
            "platform_summary",
            Some("POST /api/v1/proxy"),
            0,
            87_780_000,
        );
        summary.service_name = "mazbri-gateway".to_string();

        let mut prep = span(
            "request_prepare",
            Some("POST /api/v1/proxy"),
            500_000,
            1_500_000,
        );
        prep.service_name = "mazbri-gateway".to_string();

        let mut transport = span("transport", Some("POST /api/v1/proxy"), 520_000, 900_000);
        transport.service_name = "mazbri-gateway".to_string();

        let mut redis_nonce = span(
            "redis.set_nx_ex",
            Some("POST /api/v1/proxy"),
            600_000,
            820_000,
        );
        redis_nonce.service_name = "mazbri-gateway".to_string();
        redis_nonce.span_kind = "SPAN_KIND_CLIENT".to_string();

        let mut upstream = span(
            "upstream",
            Some("POST /api/v1/proxy"),
            2_000_000,
            86_020_000,
        );
        upstream.service_name = "mazbri-gateway".to_string();

        let mut attempt = span(
            "upstream.attempt",
            Some("POST /api/v1/proxy"),
            2_000_000,
            86_020_000,
        );
        attempt.service_name = "mazbri-gateway".to_string();
        attempt.span_kind = "SPAN_KIND_CLIENT".to_string();

        let mut bypass = span(
            "BypassHttpProxyService.Execute",
            Some("upstream.attempt"),
            3_030_000,
            85_090_000,
        );
        bypass.service_name = "mazbri-bypass".to_string();
        bypass.span_kind = "SPAN_KIND_SERVER".to_string();

        let mut wire = span(
            "upstream_wire",
            Some("BypassHttpProxyService.Execute"),
            3_150_000,
            85_000_000,
        );
        wire.service_name = "mazbri-bypass".to_string();
        wire.span_kind = "SPAN_KIND_CLIENT".to_string();

        let (ordered, _) = build_tree(vec![
            root,
            summary,
            prep,
            transport,
            redis_nonce,
            upstream,
            attempt,
            bypass,
            wire,
        ]);
        assert!(ordered.iter().all(|s| s.span_name != "platform_summary"));

        let tree_depths: Vec<(&str, usize)> = ordered
            .iter()
            .map(|s| (s.span_name.as_str(), s.depth))
            .collect();
        assert_eq!(
            tree_depths,
            vec![
                ("POST /api/v1/proxy", 0),
                ("request_prepare", 1),
                ("transport", 2),
                ("redis.set_nx_ex", 3),
                ("upstream", 1),
                ("upstream.attempt", 2),
                ("BypassHttpProxyService.Execute", 3),
                ("upstream_wire", 4),
            ]
        );

        let attempt_node = ordered
            .iter()
            .find(|s| s.span_name == "upstream.attempt")
            .expect("attempt node");
        assert_eq!(attempt_node.transit_req_ns, Some(1_030_000));
        assert_eq!(attempt_node.transit_resp_ns, Some(930_000));
        assert_eq!(attempt_node.self_duration_ns, 1_960_000);

        let (wire_ns, overhead_ns) = compute_wire_and_overhead(0, 87_780_000, &ordered);
        assert_eq!(wire_ns, Some(81_850_000));
        assert_eq!(overhead_ns, Some(5_930_000));
    }

    #[test]
    fn tree_is_depth_first_with_sorted_siblings() {
        let spans = vec![
            span("c2", Some("root"), 50, 90),
            span("g1", Some("c1"), 15, 20),
            span("root", Some("external"), 0, 100),
            span("c1", Some("root"), 10, 30),
        ];
        let (ordered, _) = build_tree(spans);
        let order: Vec<(&str, usize)> = ordered
            .iter()
            .map(|s| (s.span_id.as_str(), s.depth))
            .collect();
        assert_eq!(order, vec![("root", 0), ("c1", 1), ("g1", 2), ("c2", 1)]);
        assert_eq!(ordered[0].child_count, 2);
    }

    #[test]
    fn critical_path_follows_latest_ending_child() {
        let spans = vec![
            span("root", None, 0, 100),
            span("auth", Some("root"), 1, 8),
            span("upstream", Some("root"), 10, 95),
            span("attempt1", Some("upstream"), 10, 40),
            span("attempt2", Some("upstream"), 41, 94),
            span("billing", Some("root"), 20, 30),
        ];
        let (ordered, path) = build_tree(spans);
        assert_eq!(
            path,
            vec!["root", "upstream", "attempt2", "attempt1", "auth"]
        );
        let flagged: Vec<&str> = ordered
            .iter()
            .filter(|s| s.critical)
            .map(|s| s.span_id.as_str())
            .collect();
        assert_eq!(
            flagged,
            vec!["root", "auth", "upstream", "attempt1", "attempt2"]
        );
    }

    #[test]
    fn critical_path_skips_summary_and_enters_contained_call() {
        let mut attempt = span("upstream.attempt", Some("root"), 84, 199);
        attempt.span_kind = "SPAN_KIND_CLIENT".to_string();
        let spans = vec![
            span("root", None, 0, 222),
            span("platform_summary", Some("root"), 0, 222),
            span("auth", Some("root"), 0, 11),
            span("balance_check", Some("root"), 12, 23),
            span("upstream", Some("root"), 24, 200),
            attempt,
            span("bypass", Some("upstream.attempt"), 90, 199),
            span("billing.enqueue", Some("root"), 200, 222),
            span("post_response", Some("root"), 222, 225),
        ];
        let (_, path) = build_tree(spans);
        assert_eq!(
            path,
            vec![
                "root",
                "billing.enqueue",
                "upstream",
                "upstream.attempt",
                "bypass",
            ]
        );
    }

    #[test]
    fn critical_path_filters_micro_leaves_empty_containers_and_legacy_post_response_while_keeping_errors()
     {
        let mut main_call = span("upstream.attempt", Some("root"), 5_000, 95_000);
        main_call.span_kind = "SPAN_KIND_CLIENT".to_string();
        let mut bypass = span(
            "BypassHttpProxyService.Execute",
            Some("upstream.attempt"),
            6_000,
            94_000,
        );
        bypass.service_name = "mazbri-bypass".to_string();
        let mut err_leaf = span("err_leaf", Some("root"), 96_000, 96_500);
        err_leaf.error = true;
        // Legacy overlapping post_response extending beyond root end
        let post_resp = span("post_response", Some("root"), 98_000, 130_000);
        // 95%+ summary span
        let summary_leaf = span("summary_leaf", Some("root"), 0, 99_500);
        // Micro container whose only children are micro leaves (<5% of root)
        let micro_container = span("micro_container", Some("root"), 100, 2_000);
        let micro_child_1 = span("micro_child_1", Some("micro_container"), 150, 180);
        let micro_child_2 = span("micro_child_2", Some("micro_container"), 200, 230);
        // Plain micro leaf (<5% of root)
        let micro_leaf = span("micro_leaf", Some("root"), 3_000, 3_500);

        let spans = vec![
            span("root", None, 0, 100_000),
            summary_leaf,
            micro_container,
            micro_child_1,
            micro_child_2,
            micro_leaf,
            main_call,
            bypass,
            err_leaf,
            post_resp,
        ];
        let (_, path) = build_tree(spans);
        assert_eq!(
            path,
            vec![
                "root",
                "err_leaf",
                "upstream.attempt",
                "BypassHttpProxyService.Execute",
            ]
        );
    }

    #[test]
    fn critical_path_keeps_dominant_client_span() {
        let mut wire = span("upstream_wire", Some("upstream.http"), 350, 10_500);
        wire.service_name = "mazbri-bypass".to_string();
        wire.span_kind = "SPAN_KIND_CLIENT".to_string();

        let spans = vec![
            span("upstream.http", None, 300, 10_550),
            span("egress_build", Some("upstream.http"), 310, 320),
            span("upstream_auth", Some("upstream.http"), 330, 340),
            wire,
        ];
        let (ordered, path) = build_tree(spans);
        assert!(
            path.iter().any(|id| id == "upstream_wire"),
            "expected upstream_wire in critical path, got {path:?}"
        );
        let wire_node = ordered
            .iter()
            .find(|s| s.span_id == "upstream_wire")
            .expect("wire node");
        assert!(wire_node.critical);
    }

    #[test]
    fn orphan_spans_become_extra_roots_after_main_root() {
        let spans = vec![
            span("late", Some("missing"), 500, 600),
            span("root", None, 0, 100),
            span("child", Some("root"), 5, 50),
        ];
        let (ordered, path) = build_tree(spans);
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0].span_id, "root");
        assert_eq!(ordered[2].span_id, "late");
        assert_eq!(ordered[2].depth, 0);
        assert_eq!(path, vec!["root", "child"]);
    }

    #[test]
    fn self_parent_does_not_loop() {
        let (ordered, path) = build_tree(vec![span("a", Some("a"), 0, 1)]);
        assert_eq!(ordered.len(), 1);
        assert_eq!(path, vec!["a"]);
    }

    #[test]
    fn roots_ignore_external_parent() {
        let rows = vec![
            SkeletonRow {
                trace_id: "t1".into(),
                span_id: "a".into(),
                parent_span_id: "client".into(),
                service_name: "mazbri-gateway".into(),
                span_name: "request".into(),
                start_ns: 10,
                duration_ns: 100,
            },
            SkeletonRow {
                trace_id: "t1".into(),
                span_id: "b".into(),
                parent_span_id: "a".into(),
                service_name: "mazbri-bypass".into(),
                span_name: "Execute".into(),
                start_ns: 5,
                duration_ns: 10,
            },
        ];
        let roots = pick_roots(&rows);
        assert_eq!(
            roots.get("t1"),
            Some(&("mazbri-gateway".to_string(), "request".to_string()))
        );
    }

    #[test]
    fn spans_convert_map_attributes_and_parse_links() {
        let rows = vec![SpanDetailRow {
            span_id: "s".into(),
            parent_span_id: String::new(),
            service_name: "mazbri-gateway".into(),
            span_name: "request".into(),
            span_kind: "SPAN_KIND_SERVER".into(),
            status_code: STATUS_ERROR.into(),
            status_message: "boom".into(),
            start_ns: 1_000,
            end_ns: 3_000,
            duration_ns: 2_000,
            http_path: "/api/v1/test".into(),
            supplier_code: "upupt-rest".into(),
            span_attributes: vec![],
            resource_attributes: vec![("service.name".into(), "mazbri-gateway".into())],
            events_json: String::new(),
            links_json: r#"[{"trace_id":"t","span_id":"x"}]"#.into(),
        }];
        let spans = spans_from_rows(rows);
        assert_eq!(spans[0].duration_ns, 2_000);
        assert!(spans[0].error);
        assert_eq!(spans[0].parent_span_id, None);
        assert_eq!(
            spans[0].attributes.get("path"),
            Some(&Value::String("/api/v1/test".into()))
        );
        assert_eq!(
            spans[0].attributes.get("supplier_code"),
            Some(&Value::String("upupt-rest".into()))
        );
        assert_eq!(spans[0].events, Value::Array(Vec::new()));

        let linked = linked_from_rows(
            &[LinkedSpanRow {
                trace_id: "billing".into(),
                span_id: "b1".into(),
                service_name: "mazbri-billing".into(),
                span_name: "billing.charge_batch".into(),
                links_json: r#"[{"trace_id":"t","span_id":"x"},{"trace_id":"o","span_id":"y"}]"#
                    .into(),
            }],
            "t",
        );
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].linked_span_id, "x");
    }

    #[test]
    fn graph_merges_edge_kinds() {
        let rpc = vec![EdgeAggRow {
            source: "mazbri-gateway".into(),
            target: "mazbri-bypass".into(),
            calls: 10,
            errors: 1,
            p99_ns: 2_500_000.0,
        }];
        let storage = vec![EdgeAggRow {
            source: "mazbri-gateway".into(),
            target: "redis".into(),
            calls: 30,
            errors: 0,
            p99_ns: 1_000_000.0,
        }];
        let upstream = vec![EdgeAggRow {
            source: "mazbri-bypass".into(),
            target: "upupt-rest".into(),
            calls: 10,
            errors: 0,
            p99_ns: 100_000_000.0,
        }];
        let g = assemble_graph(0, 1, &rpc, &storage, &upstream);
        let pairs: Vec<(&str, &str, EdgeKind)> = g
            .edges
            .iter()
            .map(|e| (e.source.as_str(), e.target.as_str(), e.kind))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("mazbri-gateway", "mazbri-bypass", EdgeKind::Rpc),
                ("mazbri-gateway", "redis", EdgeKind::Storage),
                ("mazbri-bypass", "upstream:upupt-rest", EdgeKind::Upstream),
            ]
        );
        assert!((g.edges[0].p99_ms - 2.5).abs() < 1e-9);
        assert_eq!(g.nodes.len(), 4);
    }

    #[test]
    fn search_bound_applies_filters_and_pagination() {
        let filter = TraceSearchFilter {
            start: 100,
            end: 200,
            trace_ids: Some(vec!["ab".into()]),
            service: Some("mazbri-bypass".into()),
            min_duration_ms: Some(1_500),
            max_duration_ms: None,
            errors_only: true,
            exclude_internal: false,
            page: 3,
            page_size: 9_999,
        };
        let q = build_search_bound(&filter);
        assert!(q.sql.contains("FROM otel_traces"));
        assert!(q.sql.contains("trace_id IN (?)"));
        assert!(q.sql.contains("service_name = ?"));
        assert!(q.sql.contains("HAVING"));
        assert!(q.sql.contains("ORDER BY duration_ns DESC LIMIT ? OFFSET ?"));
        assert!(q.binds.contains(&BoundValue::I64(1_500_000_000)));
        assert!(q.binds.contains(&BoundValue::U64(100)));
        assert!(q.binds.contains(&BoundValue::U64(200)));

        let count_q = build_search_count_bound(&filter);
        assert!(count_q.sql.contains("SELECT count() AS total FROM"));
        assert!(count_q.sql.contains("GROUP BY trace_id HAVING"));
    }

    #[test]
    fn fast_stage1_uses_top_level_http_path() {
        let filter = TraceSearchFilter {
            start: 100,
            end: 200,
            exclude_internal: true,
            page: 1,
            page_size: 20,
            ..TraceSearchFilter::default()
        };
        let q = build_fast_stage1_bound(&filter, 21, 0);
        assert!(q.sql.contains("FROM otel_traces_entry"));
        assert!(q.sql.contains("service_name = 'mazbri-gateway'"));
        assert!(q.sql.contains("NOT startsWith(http_path, '/api/v1/mgmt/')"));
        assert!(
            q.sql
                .contains("ORDER BY timestamp DESC, trace_id DESC LIMIT ? OFFSET ?")
        );
        assert!(!q.sql.contains("AS start_ns"));
        assert_eq!(
            q.binds,
            vec![
                BoundValue::I64(100),
                BoundValue::I64(200),
                BoundValue::U64(21),
                BoundValue::U64(0),
            ]
        );

        assert_eq!(
            progressive_stage1_starts(0, 3600, 0, 21),
            vec![3585, 3480, 3000, 0]
        );
        assert_eq!(progressive_stage1_starts(100, 150, 0, 21), vec![100]);
        assert_eq!(progressive_stage1_starts(0, 3600, 500, 21), vec![0]);

        let ids = vec!["trace-1".to_string(), "trace-2".to_string()];
        let ts_q = build_stage2_trace_id_ts_bound(&ids, 100, 200);
        assert!(ts_q.sql.contains("FROM otel_traces_trace_id_ts"));
        assert!(ts_q.sql.contains("count() AS cnt"));
        let spans_q = build_stage2_spans_bound(&ids, 100, 200);
        assert!(spans_q.sql.contains("FROM otel_traces"));
        assert!(spans_q.sql.contains("status_code"));

        let with_internal = TraceSearchFilter {
            start: 100,
            end: 200,
            exclude_internal: false,
            page: 1,
            page_size: 20,
            ..TraceSearchFilter::default()
        };
        let q_all = build_fast_stage1_bound(&with_internal, 21, 0);
        assert!(q_all.sql.contains("startsWith(span_name, 'billing.')"));
        let q_search_excl = build_search_bound(&filter);
        assert!(
            q_search_excl
                .sql
                .contains("startsWith(span_name, 'billing.')")
        );
    }

    #[test]
    fn detail_and_edges_queries_target_clickhouse_tables() {
        let idx = build_trace_id_ts_bound("abcd");
        assert!(idx.sql.contains("FROM otel_traces_trace_id_ts"));
        let detail = build_detail_bound("abcd", 95, 105);
        assert!(detail.sql.contains("FROM otel_traces"));
        assert!(detail.sql.contains("http_path, supplier_code"));
        let linked = build_linked_from_bound("abcd", 100);
        assert!(linked.sql.contains("has(linked_trace_ids, ?)"));
        let upstream = build_upstream_edges_bound(1, 2);
        assert!(upstream.sql.contains("p.supplier_code != ''"));
        assert!(upstream.sql.contains("quantileTDigest(0.99)"));
        let svcs = build_services_bound(100, 200);
        assert!(svcs.sql.contains("FROM otel_traces"));
        assert!(svcs.sql.contains("GROUP BY service_name"));
    }

    #[test]
    fn id_validation() {
        assert!(validate_trace_id("63F05844CA1775B24FF3B5D7BD4F9F8A").is_ok());
        assert!(validate_trace_id("x' OR 1=1").is_err());
        assert!(validate_service_name("mazbri-gateway").is_ok());
        assert!(validate_service_name("a'b").is_err());
    }

    #[test]
    fn ns_conversion() {
        assert!((ns_to_ms(1_500_000) - 1.5).abs() < 1e-12);
        assert!((ns_to_ms(1_793_495_098_958_500_000) - 1_793_495_098_958.5).abs() < 1e-3);
    }
}
