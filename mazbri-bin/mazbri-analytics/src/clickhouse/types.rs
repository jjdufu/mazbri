//! `ClickHouse` `RowBinary` wire types.
//!
//! These structs mirror `ClickHouse` column types exactly (widths and nullability).
//! Domain models in `crate::models` stay chrono/API-friendly; convert at the boundary.

use crate::models::RequestLogEntry;
use chrono::{DateTime, TimeZone, Utc};
use mazbri_core::num::SaturatingFrom;
use serde::Deserialize;

/// `DateTime64(9)` → unix epoch nanoseconds.
#[inline]
#[must_use]
pub fn datetime64_ns_to_utc(ns: i64) -> DateTime<Utc> {
    let secs = ns.div_euclid(1_000_000_000);
    let nanos = u32::saturating_from(ns.rem_euclid(1_000_000_000));
    DateTime::from_timestamp(secs, nanos).unwrap_or(DateTime::UNIX_EPOCH)
}

/// `DateTime` → unix epoch seconds (u32 in `RowBinary`).
#[inline]
fn datetime_secs_to_utc(secs: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(i64::from(secs), 0)
        .single()
        .unwrap_or_else(|| Utc.timestamp_opt(0, 0).single().expect("epoch"))
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct RequestLogKeyRow {
    /// DateTime64(9) nanoseconds
    pub timestamp: i64,
    pub request_id: String,
    pub event_target: String,
    pub attempt_order: u32,
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct RequestLogRow {
    /// DateTime64(9) nanoseconds
    pub timestamp: i64,
    pub service: String,
    pub host: String,
    pub instance_id: String,
    pub event_target: String,
    pub message: String,
    pub request_id: String,
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: String,
    pub tenant_id: String,
    pub tenant_code: String,
    pub product_id: String,
    pub supplier_id: String,
    pub supplier_code: String,
    pub channel_id: String,
    pub channel_code: String,
    pub attempt_order: u32,
    pub method: String,
    pub protocol: String,
    pub host_header: String,
    pub path: String,
    pub route_template: String,
    pub status_code: u16,
    pub duration_us: u64,
    pub upstream_host: String,
    pub upstream_status_code: u16,
    pub upstream_service_time_us: u64,
    pub dependency_wait_us: u64,
    pub internal_us: u64,
    pub post_response_us: u64,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub client_ip: String,
    pub xff: String,
    pub user_agent: String,
    pub cache_hit: bool,
    pub fallback_used: bool,
    pub retry_count: u32,
    pub error_code: String,
    pub error_stage: String,
    pub response_flags: String,
    pub error_source: String,
    pub retry_reasons: Vec<String>,
    pub api_key_id: String,
    pub client_request_id: String,
    pub upstream_request_id: String,
    pub log_file: String,
    pub event_id: String,
    pub biz_fingerprint: String,
    pub request_body_sha256: String,
    pub response_body_sha256: String,
    pub payload_stored: bool,
    pub served_by: String,
}

impl From<RequestLogRow> for RequestLogEntry {
    fn from(row: RequestLogRow) -> Self {
        Self {
            timestamp: datetime64_ns_to_utc(row.timestamp),
            timestamp_ns: row.timestamp.to_string(),
            service: row.service,
            host: row.host,
            instance_id: row.instance_id,
            event_target: row.event_target,
            message: row.message,
            request_id: row.request_id,
            trace_id: row.trace_id,
            span_id: row.span_id,
            parent_span_id: row.parent_span_id,
            tenant_id: row.tenant_id,
            tenant_code: row.tenant_code,
            product_id: row.product_id,
            supplier_id: row.supplier_id,
            supplier_code: row.supplier_code,
            channel_id: row.channel_id,
            channel_code: row.channel_code,
            attempt_order: row.attempt_order,
            method: row.method,
            protocol: row.protocol,
            host_header: row.host_header,
            path: row.path,
            route_template: row.route_template,
            status_code: row.status_code,
            duration_us: row.duration_us,
            upstream_host: row.upstream_host,
            upstream_status_code: row.upstream_status_code,
            upstream_service_time_us: row.upstream_service_time_us,
            dependency_wait_us: row.dependency_wait_us,
            internal_us: row.internal_us,
            post_response_us: row.post_response_us,
            request_bytes: row.request_bytes,
            response_bytes: row.response_bytes,
            client_ip: row.client_ip,
            xff: row.xff,
            user_agent: row.user_agent,
            cache_hit: row.cache_hit,
            fallback_used: row.fallback_used,
            retry_count: row.retry_count,
            error_code: row.error_code,
            error_stage: row.error_stage,
            response_flags: row.response_flags,
            error_source: row.error_source,
            retry_reasons: row.retry_reasons,
            api_key_id: row.api_key_id,
            client_request_id: row.client_request_id,
            upstream_request_id: row.upstream_request_id,
            log_file: row.log_file,
            event_id: row.event_id,
            biz_fingerprint: row.biz_fingerprint,
            request_body_sha256: row.request_body_sha256,
            response_body_sha256: row.response_body_sha256,
            payload_stored: row.payload_stored,
            served_by: row.served_by,
        }
    }
}

/// 内部 7 列排序键 `FINAL` 精确点查请求参数。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadIndexLookupRequest {
    pub tenant_id: String,
    pub product_id: String,
    /// 十进制 Unix 纳秒整数字符串，后端解析为正 `i64`
    pub timestamp_ns: String,
    pub request_id: String,
    pub event_id: String,
    pub attempt_order: u32,
}

/// 内部 7 列排序键 `FINAL` 精确点查响应。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PayloadIndexLookupResponse {
    pub found: bool,
    pub payload_stored: bool,
    pub payload_key: String,
    pub biz_fingerprint: String,
    pub request_body_sha256: String,
    pub response_body_sha256: String,
    pub served_by: String,
    pub status_code: u16,
}

/// `request_logs FINAL` 载荷索引点查 `RowBinary` 行。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct PayloadIndexLookupRow {
    pub payload_key: String,
    pub payload_stored: bool,
    pub biz_fingerprint: String,
    pub request_body_sha256: String,
    pub response_body_sha256: String,
    pub served_by: String,
    pub status_code: u16,
}

#[derive(clickhouse::Row, Deserialize)]
pub struct TotalRow {
    pub total: u64,
}

#[derive(Debug, Clone, clickhouse::Row, Deserialize, serde::Serialize)]
pub struct UpstreamHourlyUsageRow {
    pub supplier_id: String,
    pub supplier_code: String,
    pub channel_id: String,
    pub channel_code: String,
    pub total_calls: u64,
    pub success_calls: u64,
    pub failed_calls: u64,
    pub total_payload_bytes: u64,
    pub total_latency_ms: u64,
}

/// 窗口内活跃产品去重 ID 行。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct ActiveProductIdRow {
    pub product_id: String,
}

/// 按整点小时（UTC）分桶的上游旁路用量 `RowBinary` 行。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct UpstreamHourlyBucketWireRow {
    pub window_start_unix: u32,
    pub supplier_id: String,
    pub supplier_code: String,
    pub channel_id: String,
    pub channel_code: String,
    pub total_calls: u64,
    pub success_calls: u64,
    pub failed_calls: u64,
    pub total_payload_bytes: u64,
    pub total_latency_ms: u64,
}

/// 对外序列化的按整点小时分桶上游用量记录。
#[derive(Debug, Clone, serde::Serialize)]
pub struct UpstreamHourlyBucketEntry {
    pub window_start: DateTime<Utc>,
    pub supplier_id: String,
    pub supplier_code: String,
    pub channel_id: String,
    pub channel_code: String,
    pub total_calls: u64,
    pub success_calls: u64,
    pub failed_calls: u64,
    pub total_payload_bytes: u64,
    pub total_latency_ms: u64,
}

impl From<UpstreamHourlyBucketWireRow> for UpstreamHourlyBucketEntry {
    fn from(row: UpstreamHourlyBucketWireRow) -> Self {
        Self {
            window_start: datetime_secs_to_utc(row.window_start_unix),
            supplier_id: row.supplier_id,
            supplier_code: row.supplier_code,
            channel_id: row.channel_id,
            channel_code: row.channel_code,
            total_calls: row.total_calls,
            success_calls: row.success_calls,
            failed_calls: row.failed_calls,
            total_payload_bytes: row.total_payload_bytes,
            total_latency_ms: row.total_latency_ms,
        }
    }
}

/// 调用直方图桶。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct CallHistogramRow {
    pub ts: u32,
    pub calls: u64,
    pub errors: u64,
    pub avg_duration_us: f64,
    pub p95_duration_us: f64,
}

/// `otel_traces_trace_id_ts` 批量时间窗定位行。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct TraceStageBoundsRow {
    pub cnt: u64,
    pub min_s: i64,
    pub max_s: i64,
}

/// `otel_traces` 阶段 Span 行。
#[derive(Debug, Clone, clickhouse::Row, Deserialize)]
pub struct TraceStageSpanRow {
    pub trace_id: String,
    pub service_name: String,
    pub span_name: String,
    pub status_code: String,
    pub status_message: String,
    pub start_ns: i64,
    pub duration_ns: i64,
    pub span_attributes: Vec<(String, String)>,
}

/// 对外的阶段耗时记录。
#[derive(Debug, Clone, serde::Serialize)]
pub struct StageLogEntry {
    pub timestamp: DateTime<Utc>,
    pub service: String,
    pub target: String,
    pub request_id: String,
    pub attempt_order: u32,
    pub stage_name: String,
    pub stage_us: u64,
    pub status_code: u16,
    pub error_code: String,
    pub error_stage: String,
    pub upstream_mode: String,
    pub result: String,
}
