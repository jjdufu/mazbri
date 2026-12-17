use super::{AppState, HandlerError, parse_time_string};
use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use mazbri_analytics::RequestLogEntry;
use mazbri_analytics::clickhouse::types::PayloadIndexLookupRequest;
use mazbri_analytics::error::AnalyticsError;
use mazbri_analytics::greptimedb::{EventTarget, RequestLogQueryParams};
use mazbri_core::num::SaturatingFrom;
use mazbri_core::validation::limits;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
const MAX_PAGE_SIZE: u32 = limits::MAX_PAGE_SIZE;
const MAX_TOTAL_RESULTS: u64 = limits::MAX_TOTAL_RESULTS;
/// Latest-universe size for open list/search (no time range, non-selective).
const LATEST_UNIVERSE_SIZE: usize = limits::MAX_TOTAL_RESULTS_USIZE;
fn default_page() -> u32 {
    1
}
fn default_page_size() -> u32 {
    20
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestLogQueryRequest {
    #[serde(default)]
    pub start_time: Option<String>,
    #[serde(default)]
    pub end_time: Option<String>,
    /// Free-text keyword (`q`).
    #[serde(default)]
    pub q: Option<String>,
    /// JSON array of `ListFilter` objects.
    #[serde(default)]
    pub filters: Option<String>,
    #[serde(default)]
    pub duration_us_gte: Option<u64>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub tenant_code: Option<String>,
    #[serde(default)]
    pub product_id: Option<String>,
    #[serde(default)]
    pub supplier_id: Option<String>,
    #[serde(default)]
    pub supplier_code: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub channel_code: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub route_template: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub client_ip: Option<String>,
    #[serde(default)]
    pub upstream_host: Option<String>,
    #[serde(default)]
    pub upstream_status_code: Option<u16>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error_stage: Option<String>,
    #[serde(default)]
    pub response_flags: Option<String>,
    #[serde(default)]
    pub status_code: Option<u16>,
    /// Access-log writer scope: `gateway` (customer calls) / `bypass` (upstream calls) / `billing`.
    #[serde(default)]
    pub event_target: Option<EventTarget>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}
impl RequestLogQueryRequest {
    /// Maximum reachable page for the given page size under the browse-depth cap.
    pub fn max_page_for(page_size: u32) -> u32 {
        let page_size = u64::from(page_size.clamp(1, MAX_PAGE_SIZE));
        u32::saturating_from(MAX_TOTAL_RESULTS.div_ceil(page_size).max(1))
    }

    pub fn validate(&self) -> Result<(), String> {
        let page_size = self.page_size.clamp(1, MAX_PAGE_SIZE);
        let max_page = Self::max_page_for(page_size);
        if self.page > max_page {
            return Err(format!(
                "页码超过最大深度限制 (page: {}, max: {})",
                self.page, max_page
            ));
        }
        Ok(())
    }
    pub fn capped_page_size(&self) -> u32 {
        self.page_size.clamp(1, MAX_PAGE_SIZE)
    }
    pub fn capped_offset(&self) -> u32 {
        let page = if self.page == 0 { 1 } else { self.page };
        let page_size = self.capped_page_size();
        let offset = u64::from(page.saturating_sub(1)) * u64::from(page_size);
        u32::saturating_from(offset.min(MAX_TOTAL_RESULTS.saturating_sub(1)))
    }

    /// Exact id lookups may span full history; free-form list queries may not.
    fn is_selective_lookup(&self) -> bool {
        self.request_id
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
            || self
                .trace_id
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryMode {
    /// Exact `request_id` / `trace_id` — full history.
    Selective,
    /// Explicit time bounds — search within range (full volume in range).
    Ranged,
    /// No time bounds — latest N universe then filter.
    Latest,
}

impl QueryMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Selective => "selective",
            Self::Ranged => "ranged",
            Self::Latest => "latest",
        }
    }
}

/// Clock-skew slack (seconds) for retention window validation.
const RETENTION_SKEW_SECS: i64 = 60;

/// Normalize ranged mode bounds: fill missing side; only-upper gets retention lookback.
fn normalize_ranged_bounds(
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
    retention_days: u32,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let now = Utc::now();
    let lookback = Duration::days(i64::from(retention_days.max(1)));
    match (start_time, end_time) {
        (Some(s), Some(e)) => {
            if s <= e {
                (s, e)
            } else {
                (e, s)
            }
        }
        (Some(s), None) => (s, now),
        (None, Some(e)) => (e - lookback, e),
        (None, None) => (now - lookback, now),
    }
}

fn parse_f64_timestamp(n: f64) -> Option<DateTime<Utc>> {
    if !n.is_finite() {
        return None;
    }
    let secs: i64 = format!("{:.0}", n.trunc()).parse().ok()?;
    DateTime::from_timestamp(secs, 0)
}

fn parse_filter_timestamp_value(v: &mazbri_core::list_query::FilterValue) -> Option<DateTime<Utc>> {
    match v {
        mazbri_core::list_query::FilterValue::String(s) => parse_time_string(s),
        mazbri_core::list_query::FilterValue::Number(n) => parse_f64_timestamp(*n),
        _ => None,
    }
}

/// 校验访问日志明细查询窗口不超出保留期（选择性精确 ID 查询不在此限）。
pub(super) fn validate_request_log_retention(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    filters: &[mazbri_core::list_query::ListFilter],
    now: DateTime<Utc>,
    retention_days: u32,
) -> Result<(), HandlerError> {
    let days = retention_days.max(1);
    let max_span = Duration::days(i64::from(days)) + Duration::seconds(RETENTION_SKEW_SECS);
    let min_start = now - max_span;

    if let (Some(s), Some(e)) = (start, end)
        && e - s > max_span
    {
        return Err(HandlerError {
            error: "time_range_exceeds_retention".to_string(),
            message: format!("访问日志明细仅保留 {days} 天，查询时间跨度不能超过 {days} 天"),
        });
    }
    if let Some(s) = start
        && s < min_start
    {
        return Err(HandlerError {
            error: "time_range_exceeds_retention".to_string(),
            message: format!("访问日志明细仅保留 {days} 天，查询开始时间早于保留下界"),
        });
    }
    for f in filters {
        if f.field != "timestamp" {
            continue;
        }
        let check_ts = |ts: DateTime<Utc>| -> Result<(), HandlerError> {
            if ts < min_start {
                return Err(HandlerError {
                    error: "time_range_exceeds_retention".to_string(),
                    message: format!("访问日志明细仅保留 {days} 天，筛选时间早于保留下界"),
                });
            }
            Ok(())
        };
        if let Some(val) = f.value.as_ref() {
            match val {
                mazbri_core::list_query::FilterValue::StringArray(arr) => {
                    for s in arr {
                        if let Some(ts) = parse_time_string(s) {
                            check_ts(ts)?;
                        }
                    }
                }
                mazbri_core::list_query::FilterValue::NumberArray(arr) => {
                    for &n in arr {
                        if let Some(ts) = parse_f64_timestamp(n) {
                            check_ts(ts)?;
                        }
                    }
                }
                other => {
                    if let Some(ts) = parse_filter_timestamp_value(other) {
                        check_ts(ts)?;
                    }
                }
            }
        }
    }
    Ok(())
}
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogItem {
    pub timestamp: DateTime<Utc>,
    pub timestamp_ns: String,
    pub service: String,
    pub host: String,
    pub instance_id: String,
    #[serde(rename = "target")]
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
impl From<RequestLogEntry> for RequestLogItem {
    fn from(entry: RequestLogEntry) -> Self {
        Self {
            timestamp: entry.timestamp,
            timestamp_ns: entry.timestamp_ns,
            service: entry.service,
            host: entry.host,
            instance_id: entry.instance_id,
            event_target: entry.event_target,
            message: entry.message,
            request_id: entry.request_id,
            trace_id: entry.trace_id,
            span_id: entry.span_id,
            parent_span_id: entry.parent_span_id,
            tenant_id: entry.tenant_id,
            tenant_code: entry.tenant_code,
            product_id: entry.product_id,
            supplier_id: entry.supplier_id,
            supplier_code: entry.supplier_code,
            channel_id: entry.channel_id,
            channel_code: entry.channel_code,
            attempt_order: entry.attempt_order,
            method: entry.method,
            protocol: entry.protocol,
            host_header: entry.host_header,
            path: entry.path,
            route_template: entry.route_template,
            status_code: entry.status_code,
            duration_us: entry.duration_us,
            upstream_host: entry.upstream_host,
            upstream_status_code: entry.upstream_status_code,
            upstream_service_time_us: entry.upstream_service_time_us,
            dependency_wait_us: entry.dependency_wait_us,
            internal_us: entry.internal_us,
            post_response_us: entry.post_response_us,
            request_bytes: entry.request_bytes,
            response_bytes: entry.response_bytes,
            client_ip: entry.client_ip,
            xff: entry.xff,
            user_agent: entry.user_agent,
            cache_hit: entry.cache_hit,
            fallback_used: entry.fallback_used,
            retry_count: entry.retry_count,
            error_code: entry.error_code,
            error_stage: entry.error_stage,
            response_flags: entry.response_flags,
            error_source: entry.error_source,
            retry_reasons: entry.retry_reasons,
            api_key_id: entry.api_key_id,
            client_request_id: entry.client_request_id,
            upstream_request_id: entry.upstream_request_id,
            log_file: entry.log_file,
            event_id: entry.event_id,
            biz_fingerprint: entry.biz_fingerprint,
            request_body_sha256: entry.request_body_sha256,
            response_body_sha256: entry.response_body_sha256,
            payload_stored: entry.payload_stored,
            served_by: entry.served_by,
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct RequestLogQueryResponse {
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub total_pages: u32,
    /// `latest` | `ranged` | `selective`
    pub query_mode: String,
    /// Present when `query_mode` is `latest` (universe size used for the inner Top-N).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub universe_size: Option<u64>,
    /// True when total exceeds the offset browse depth (pager is capped).
    pub browse_capped: bool,
    pub data: Vec<RequestLogItem>,
}
pub(super) fn bad_request(error: HandlerError) -> Response {
    (StatusCode::BAD_REQUEST, Json(error)).into_response()
}

fn list_query_error(e: mazbri_core::list_query::ListQueryError) -> HandlerError {
    HandlerError {
        error: e.code.to_string(),
        message: e.message,
    }
}

/// 解析 `filters` JSON 与 `duration_us_gte` 扁平过滤参数，并校验。
pub(super) fn parse_request_filters(
    req: &RequestLogQueryRequest,
) -> Result<Vec<mazbri_core::list_query::ListFilter>, HandlerError> {
    let mut filters = mazbri_core::list_query::parse_filters_json(req.filters.as_deref())
        .map_err(list_query_error)?;
    if let Some(duration_us_gte) = req.duration_us_gte {
        filters.push(mazbri_core::list_query::ListFilter {
            field: "duration_us".to_string(),
            op: mazbri_core::list_query::FilterOp::Gte,
            value: Some(mazbri_core::list_query::FilterValue::Number(
                mazbri_core::num::u64_to_f64(duration_us_gte),
            )),
        });
    }
    mazbri_core::list_query::validate_call_monitor_filters(&filters).map_err(list_query_error)?;
    Ok(filters)
}

pub(super) fn parse_optional_time(
    value: Option<&String>,
    field: &str,
) -> Result<Option<DateTime<Utc>>, HandlerError> {
    let Some(s) = value else {
        return Ok(None);
    };
    parse_time_string(s).map(Some).ok_or_else(|| HandlerError {
        error: format!("invalid_{field}"),
        message: format!("{field} 格式无效，请使用 Unix 时间戳或 ISO 8601 格式"),
    })
}

/// 查询时间窗：`(start, end, latest_universe_limit, universe_size)`。
pub(super) type TimeWindow = (
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<usize>,
    Option<u64>,
);

fn resolve_time_window(
    query_mode: QueryMode,
    parsed_start: Option<DateTime<Utc>>,
    parsed_end: Option<DateTime<Utc>>,
    filters: &[mazbri_core::list_query::ListFilter],
    retention_days: u32,
) -> TimeWindow {
    use mazbri_core::list_query::FilterOp;
    let lookback = Duration::days(i64::from(retention_days.max(1)));
    match query_mode {
        QueryMode::Selective => (None, None, None, None),
        QueryMode::Latest => (
            None,
            None,
            Some(LATEST_UNIVERSE_SIZE),
            Some(LATEST_UNIVERSE_SIZE as u64),
        ),
        // Explicit start/end params always normalize both sides.
        QueryMode::Ranged if parsed_start.is_some() || parsed_end.is_some() => {
            let (s, e) = normalize_ranged_bounds(parsed_start, parsed_end, retention_days);
            (Some(s), Some(e), None, None)
        }
        QueryMode::Ranged => {
            let has_ts = |ops: &[FilterOp]| {
                filters
                    .iter()
                    .any(|f| f.field == "timestamp" && ops.contains(&f.op))
            };
            let has_ts_lower =
                has_ts(&[FilterOp::Gt, FilterOp::Gte, FilterOp::Between, FilterOp::Eq]);
            let has_ts_upper =
                has_ts(&[FilterOp::Lt, FilterOp::Lte, FilterOp::Between, FilterOp::Eq]);
            // Filter-only time range: inject safety floor when no lower bound exists.
            let now = Utc::now();
            let start = (!has_ts_lower).then(|| now - lookback);
            let end = (!has_ts_upper).then_some(now);
            (start, end, None, None)
        }
    }
}

pub(super) fn build_query_params(
    req: &RequestLogQueryRequest,
    filters: Vec<mazbri_core::list_query::ListFilter>,
    window: TimeWindow,
) -> RequestLogQueryParams {
    let (start_time, end_time, latest_universe_limit, _) = window;
    let q = req
        .q
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    RequestLogQueryParams {
        start_time,
        end_time,
        q,
        request_id: req.request_id.clone(),
        trace_id: req.trace_id.clone(),
        tenant_code: req.tenant_code.clone(),
        product_id: req.product_id.clone(),
        supplier_id: req.supplier_id.clone(),
        supplier_code: req.supplier_code.clone(),
        channel_id: req.channel_id.clone(),
        channel_code: req.channel_code.clone(),
        path: req.path.clone(),
        route_template: req.route_template.clone(),
        tenant_id: req.tenant_id.clone(),
        client_ip: req.client_ip.clone(),
        upstream_host: req.upstream_host.clone(),
        upstream_status_code: req.upstream_status_code,
        error_code: req.error_code.clone(),
        error_stage: req.error_stage.clone(),
        response_flags: req.response_flags.clone(),
        status_code: req.status_code,
        event_target: req.event_target,
        filters,
        latest_universe_limit,
        errors_only: false,
        limit: req.capped_page_size() as usize,
        offset: req.capped_offset() as usize,
    }
}

fn build_query_response(
    req: &RequestLogQueryRequest,
    query_mode: QueryMode,
    universe_size: Option<u64>,
    result: mazbri_analytics::greptimedb::RequestLogQueryResult,
) -> RequestLogQueryResponse {
    let page_size = req.capped_page_size();
    let max_page = RequestLogQueryRequest::max_page_for(page_size);
    let latest = matches!(query_mode, QueryMode::Latest);
    // Latest mode total is already ≤ universe; ranged/selective may exceed browse depth.
    let browse_capped = !latest && result.total > MAX_TOTAL_RESULTS;
    let display_total = if latest {
        result.total.min(MAX_TOTAL_RESULTS)
    } else {
        result.total
    };
    let total_pages = if page_size > 0 {
        let pages_from_total = u32::saturating_from(display_total.div_ceil(u64::from(page_size)));
        if latest {
            pages_from_total
        } else {
            pages_from_total.min(max_page)
        }
    } else {
        0
    };
    RequestLogQueryResponse {
        total: display_total,
        page: req.page,
        page_size,
        total_pages,
        query_mode: query_mode.as_str().to_string(),
        universe_size,
        browse_capped,
        data: result.logs.into_iter().map(RequestLogItem::from).collect(),
    }
}

pub async fn query_request_logs(
    State(state): State<AppState>,
    Query(req): Query<RequestLogQueryRequest>,
) -> Response {
    info!(
        page = req.page, page_size = req.page_size, request_id = ? req.request_id, q
        = ? req.q, path = ? req.path, tenant_id = ? req.tenant_id, product_id = ?
        req.product_id, supplier_id = ? req.supplier_id, channel_id = ? req.channel_id,
        "查询请求日志"
    );
    if let Err(e) = req.validate() {
        return bad_request(HandlerError {
            error: "invalid_pagination".to_string(),
            message: e,
        });
    }
    let filters = match parse_request_filters(&req) {
        Ok(filters) => filters,
        Err(error) => return bad_request(error),
    };
    let (parsed_start, parsed_end) = match (
        parse_optional_time(req.start_time.as_ref(), "start_time"),
        parse_optional_time(req.end_time.as_ref(), "end_time"),
    ) {
        (Ok(start), Ok(end)) => (start, end),
        (Err(error), _) | (_, Err(error)) => return bad_request(error),
    };
    if let (Some(s), Some(e)) = (parsed_start, parsed_end)
        && s >= e
    {
        return bad_request(HandlerError {
            error: "invalid_time_range".to_string(),
            message: "start_time 必须小于 end_time".to_string(),
        });
    }
    let has_time_params = parsed_start.is_some() || parsed_end.is_some();
    let has_timestamp_filters = mazbri_core::list_query::filters_have_timestamp(&filters);
    let query_mode = if req.is_selective_lookup() {
        QueryMode::Selective
    } else if has_time_params || has_timestamp_filters {
        QueryMode::Ranged
    } else {
        QueryMode::Latest
    };
    let retention_days = state.clickhouse_client.request_logs_ttl_days;
    let window = resolve_time_window(
        query_mode,
        parsed_start,
        parsed_end,
        &filters,
        retention_days,
    );
    if matches!(query_mode, QueryMode::Ranged)
        && let Err(error) =
            validate_request_log_retention(window.0, window.1, &filters, Utc::now(), retention_days)
    {
        return bad_request(error);
    }
    let universe_size = window.3;
    let params = build_query_params(&req, filters, window);
    match state.clickhouse_client.query_request_logs(&params).await {
        Ok(result) => {
            let response = build_query_response(&req, query_mode, universe_size, result);
            info!(
                total = response.total,
                page = response.page,
                total_pages = response.total_pages,
                query_mode = %response.query_mode,
                browse_capped = response.browse_capped,
                returned = response.data.len(),
                "查询完成"
            );
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(e) => {
            warn!("查询请求日志失败: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(HandlerError {
                    error: "query_failed".to_string(),
                    message: "查询失败".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// `POST /api/v1/internal/request/payload-index`：按完整 7 列排序键对 `request_logs FINAL`
/// 执行精确点查，仅供内部服务按需读取 `payload_key` 与摘要校验值。
pub async fn lookup_request_payload_index(State(state): State<AppState>, body: Bytes) -> Response {
    let req: PayloadIndexLookupRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "internal/request/payload-index 请求体无效");
            return bad_request(HandlerError {
                error: "invalid_request".to_string(),
                message: e.to_string(),
            });
        }
    };
    match state.clickhouse_client.lookup_payload_index(&req).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(AnalyticsError::Config(msg)) => bad_request(HandlerError {
            error: "invalid_params".to_string(),
            message: msg,
        }),
        Err(AnalyticsError::QueryTimeout(_)) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(HandlerError {
                error: "query_timeout".to_string(),
                message: "查询超时，请稍后重试".to_string(),
            }),
        )
            .into_response(),
        Err(AnalyticsError::TooManyRequests(_)) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(HandlerError {
                error: "too_many_requests".to_string(),
                message: "查询过于频繁，请稍后重试".to_string(),
            }),
        )
            .into_response(),
        Err(e) => {
            warn!(error = %e, "查询载荷索引失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(HandlerError {
                    error: "query_failed".to_string(),
                    message: "查询失败".to_string(),
                }),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RequestLogQueryRequest, parse_request_filters};
    use mazbri_core::list_query::{FilterOp, FilterValue};

    #[test]
    fn parses_filters_json_and_duration_us_gte_only() {
        let req = RequestLogQueryRequest {
            filters: Some(r#"[{"field":"status_code","op":"gte","value":500}]"#.to_string()),
            duration_us_gte: Some(250_000),
            ..RequestLogQueryRequest::default()
        };
        let filters = parse_request_filters(&req).expect("filters should parse");
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].field, "status_code");
        assert_eq!(filters[0].op, FilterOp::Gte);
        assert_eq!(filters[1].field, "duration_us");
        assert_eq!(filters[1].op, FilterOp::Gte);
        assert!(matches!(
            filters[1].value,
            Some(FilterValue::Number(v)) if (v - 250_000.0).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn rejects_pruned_flat_numeric_query_params() {
        for raw in [
            r#"{"duration_us_gt":100}"#,
            r#"{"duration_us_lte":100}"#,
            r#"{"status_code_gte":500}"#,
            r#"{"upstream_service_time_us_gte":100}"#,
            r#"{"internal_us_gt":100}"#,
        ] {
            assert!(
                serde_json::from_str::<RequestLogQueryRequest>(raw).is_err(),
                "expected pruned flat param to be rejected: {raw}"
            );
        }
        let ok: RequestLogQueryRequest =
            serde_json::from_str(r#"{"duration_us_gte":100}"#).expect("duration_us_gte allowed");
        assert_eq!(ok.duration_us_gte, Some(100));
    }

    #[test]
    fn request_log_item_preserves_timestamp_ns_as_string_and_never_exposes_payload_key() {
        use mazbri_analytics::clickhouse::types::RequestLogRow;
        use mazbri_analytics::models::RequestLogEntry;

        let exact_ns = 1_797_123_456_789_012_345_i64;
        let row = RequestLogRow {
            timestamp: exact_ns,
            service: "mazbri-gateway".to_string(),
            host: "h1".to_string(),
            instance_id: "i1".to_string(),
            event_target: "gateway".to_string(),
            message: "ok".to_string(),
            request_id: "req-1".to_string(),
            trace_id: "0123456789abcdef0123456789abcdef".to_string(),
            span_id: "s1".to_string(),
            parent_span_id: String::new(),
            tenant_id: "00000000-0000-0000-0000-000000000001".to_string(),
            tenant_code: "tc1".to_string(),
            product_id: "p1".to_string(),
            supplier_id: "sup1".to_string(),
            supplier_code: "sc1".to_string(),
            channel_id: "ch1".to_string(),
            channel_code: "cc1".to_string(),
            attempt_order: 1,
            method: "POST".to_string(),
            protocol: "HTTP/1.1".to_string(),
            host_header: "gw".to_string(),
            path: "/v1/test".to_string(),
            route_template: "/v1/test".to_string(),
            status_code: 200,
            duration_us: 1000,
            upstream_host: "up".to_string(),
            upstream_status_code: 200,
            upstream_service_time_us: 800,
            dependency_wait_us: 100,
            internal_us: 100,
            post_response_us: 50,
            request_bytes: 128,
            response_bytes: 256,
            client_ip: "127.0.0.1".to_string(),
            xff: String::new(),
            user_agent: "ua".to_string(),
            cache_hit: false,
            fallback_used: false,
            retry_count: 0,
            error_code: String::new(),
            error_stage: String::new(),
            response_flags: "-".to_string(),
            error_source: String::new(),
            retry_reasons: Vec::new(),
            api_key_id: "k1".to_string(),
            client_request_id: String::new(),
            upstream_request_id: String::new(),
            log_file: "/logs/gw.log".to_string(),
            event_id: "evt-1".to_string(),
            biz_fingerprint: "fp-1".to_string(),
            request_body_sha256: "req-sha".to_string(),
            response_body_sha256: "resp-sha".to_string(),
            payload_stored: true,
            served_by: "cbpro_vault".to_string(),
        };
        let entry = RequestLogEntry::from(row);
        assert_eq!(entry.timestamp_ns, "1797123456789012345");
        let resp = super::RequestLogQueryResponse {
            total: 1,
            page: 1,
            page_size: 20,
            total_pages: 1,
            query_mode: "ranged".to_string(),
            universe_size: None,
            browse_capped: false,
            data: vec![super::RequestLogItem::from(entry)],
        };
        let json = serde_json::to_value(&resp).expect("serialize");
        let item = &json["data"][0];
        assert_eq!(item["timestamp_ns"], "1797123456789012345");
        assert!(item["timestamp_ns"].is_string());
        assert_eq!(item["event_id"], "evt-1");
        assert_eq!(item["biz_fingerprint"], "fp-1");
        assert_eq!(item["request_body_sha256"], "req-sha");
        assert_eq!(item["response_body_sha256"], "resp-sha");
        assert_eq!(item["payload_stored"], true);
        assert_eq!(item["served_by"], "cbpro_vault");
        assert!(item.get("payload_key").is_none());
        assert!(
            !serde_json::to_string(&resp)
                .expect("str")
                .contains("payload_key")
        );
    }
}
