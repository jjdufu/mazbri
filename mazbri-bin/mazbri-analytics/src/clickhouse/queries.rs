use super::types::PayloadIndexLookupRequest;
use crate::error::{AnalyticsError, Result};
use crate::greptimedb::SanitizationError;
use crate::greptimedb::{
    EventTarget, RequestLogQueryParams, validate_numeric_param, validate_uuid_param,
};
use chrono::{DateTime, Utc};
use mazbri_core::call_semantics::{SQL_COUNT_FAILURES, SQL_COUNT_SUCCESSES, SQL_IS_FAILURE};
use mazbri_core::list_query::{BoundCond, BoundValue, escape_like};
use mazbri_core::num::SaturatingFrom;

const MAX_PARAM_BYTES: usize = 512;
const MAX_PAYLOAD_INDEX_ID_BYTES: usize = 128;

fn format_utc_ns(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S%.9f").to_string()
}

fn validate_scalar_with_max<'a>(
    field: &str,
    value: &'a str,
    max_bytes: usize,
) -> std::result::Result<&'a str, SanitizationError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(SanitizationError(format!("{field} cannot be empty")));
    }
    if trimmed.len() > max_bytes {
        return Err(SanitizationError(format!("{field} exceeds max length")));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(SanitizationError(format!(
            "{field} contains control character"
        )));
    }
    Ok(trimmed)
}

fn validate_bound_scalar<'a>(field: &str, value: &'a str) -> Result<&'a str> {
    Ok(validate_scalar_with_max(field, value, MAX_PARAM_BYTES)?)
}

/// Escape `\` and `_` for explicit `LIKE` parameters (where caller may pass `%` wildcards),
/// while allowing `?`, `'`, `&`, `=` safely via `.bind(...)`.
fn escape_explicit_like(field: &str, value: &str) -> Result<String> {
    let s = validate_bound_scalar(field, value)?;
    Ok(s.replace('\\', "\\\\").replace('_', "\\_"))
}

#[must_use]
pub fn build_where_clause(conditions: &[BoundCond]) -> BoundCond {
    if conditions.is_empty() {
        return BoundCond::default();
    }
    let mut parts = Vec::with_capacity(conditions.len());
    let mut binds = Vec::new();
    for cond in conditions {
        parts.push(cond.sql.as_str());
        binds.extend(cond.binds.iter().cloned());
    }
    BoundCond {
        sql: format!(" WHERE {}", parts.join(" AND ")),
        binds,
    }
}

fn event_target_scope_cond(target: EventTarget) -> BoundCond {
    let sql = match target {
        EventTarget::Gateway => "service = 'mazbri-gateway' AND event_target = ?",
        EventTarget::Bypass => "service = 'mazbri-bypass' AND event_target = ?",
        EventTarget::Billing => "event_target = ?",
    };
    BoundCond::with_binds(sql, vec![BoundValue::Str(target.as_str().to_string())])
}

/// Event-target scope only — used as the inner scope for "latest N" universe queries.
#[must_use]
pub fn build_request_log_scope_conditions(params: &RequestLogQueryParams) -> Vec<BoundCond> {
    params
        .event_target
        .map(event_target_scope_cond)
        .into_iter()
        .collect()
}

fn push_eq_cond(conditions: &mut Vec<BoundCond>, col: &str, opt: Option<&str>) -> Result<()> {
    if let Some(v) = opt.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = validate_bound_scalar(col, v)?;
        conditions.push(BoundCond::with_binds(
            format!("{col} = ?"),
            vec![BoundValue::Str(clean.to_string())],
        ));
    }
    Ok(())
}

fn push_uuid_cond(conditions: &mut Vec<BoundCond>, col: &str, opt: Option<&str>) -> Result<()> {
    if let Some(v) = opt.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_uuid_param(v)?;
        conditions.push(BoundCond::with_binds(
            format!("{col} = ?"),
            vec![BoundValue::Str(validated.to_string())],
        ));
    }
    Ok(())
}

fn push_like_cond(conditions: &mut Vec<BoundCond>, col: &str, opt: Option<&str>) -> Result<()> {
    if let Some(v) = opt.filter(|s| !s.trim().is_empty()) {
        let pat = escape_explicit_like(col, v)?;
        conditions.push(BoundCond::with_binds(
            format!("{col} LIKE ?"),
            vec![BoundValue::Str(pat)],
        ));
    }
    Ok(())
}

fn push_search_keyword_cond(conditions: &mut Vec<BoundCond>, q: &str) -> Result<()> {
    const SEARCH_COLS: [&str; 11] = [
        "request_id",
        "trace_id",
        "tenant_id",
        "tenant_code",
        "product_id",
        "supplier_code",
        "channel_code",
        "path",
        "client_ip",
        "upstream_host",
        "error_code",
    ];
    let raw = validate_bound_scalar("q", q)?;
    let pattern = format!("%{}%", escape_like(raw));
    let or_sql = SEARCH_COLS
        .iter()
        .map(|c| format!("{c} LIKE ?"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let binds = (0..SEARCH_COLS.len())
        .map(|_| BoundValue::Str(pattern.clone()))
        .collect();
    conditions.push(BoundCond::with_binds(format!("({or_sql})"), binds));
    Ok(())
}

/// Non-scope predicates (time `[start, end)`, `q`, structured filters, ids, …).
pub fn build_request_log_filter_conditions(
    params: &RequestLogQueryParams,
    include_time_bounds: bool,
) -> Result<Vec<BoundCond>> {
    let mut conditions: Vec<BoundCond> = Vec::new();
    if include_time_bounds {
        if let Some(start_time) = &params.start_time {
            conditions.push(BoundCond::with_binds(
                "timestamp >= toDateTime64(?, 9, 'UTC')",
                vec![BoundValue::Str(format_utc_ns(start_time))],
            ));
        }
        if let Some(end_time) = &params.end_time {
            conditions.push(BoundCond::with_binds(
                "timestamp < toDateTime64(?, 9, 'UTC')",
                vec![BoundValue::Str(format_utc_ns(end_time))],
            ));
        }
    }
    if params.errors_only {
        conditions.push(BoundCond::plain(SQL_IS_FAILURE));
    }
    if let Some(ref q) = params.q {
        push_search_keyword_cond(&mut conditions, q)?;
    }
    for filter in &params.filters {
        let cond = mazbri_core::list_query::compile_filter_condition(filter)
            .map_err(|e| SanitizationError(format!("{}: {}", e.code, e.message)))?;
        conditions.push(cond);
    }
    push_eq_cond(&mut conditions, "request_id", params.request_id.as_deref())?;
    push_eq_cond(&mut conditions, "trace_id", params.trace_id.as_deref())?;
    push_like_cond(&mut conditions, "path", params.path.as_deref())?;
    push_uuid_cond(&mut conditions, "tenant_id", params.tenant_id.as_deref())?;
    push_eq_cond(
        &mut conditions,
        "tenant_code",
        params.tenant_code.as_deref(),
    )?;
    push_eq_cond(&mut conditions, "product_id", params.product_id.as_deref())?;
    push_uuid_cond(
        &mut conditions,
        "supplier_id",
        params.supplier_id.as_deref(),
    )?;
    push_uuid_cond(&mut conditions, "channel_id", params.channel_id.as_deref())?;
    push_eq_cond(
        &mut conditions,
        "supplier_code",
        params.supplier_code.as_deref(),
    )?;
    push_eq_cond(
        &mut conditions,
        "channel_code",
        params.channel_code.as_deref(),
    )?;
    push_like_cond(
        &mut conditions,
        "route_template",
        params.route_template.as_deref(),
    )?;
    push_eq_cond(&mut conditions, "client_ip", params.client_ip.as_deref())?;
    push_eq_cond(
        &mut conditions,
        "upstream_host",
        params.upstream_host.as_deref(),
    )?;
    if let Some(upstream_status_code) = params.upstream_status_code {
        conditions.push(BoundCond::with_binds(
            "upstream_status_code = ?",
            vec![BoundValue::U16(upstream_status_code)],
        ));
    }
    push_eq_cond(&mut conditions, "error_code", params.error_code.as_deref())?;
    push_eq_cond(
        &mut conditions,
        "error_stage",
        params.error_stage.as_deref(),
    )?;
    push_eq_cond(
        &mut conditions,
        "response_flags",
        params.response_flags.as_deref(),
    )?;
    if let Some(status_code) = params.status_code {
        conditions.push(BoundCond::with_binds(
            "status_code = ?",
            vec![BoundValue::U16(status_code)],
        ));
    }
    Ok(conditions)
}

pub fn build_request_log_conditions(params: &RequestLogQueryParams) -> Result<Vec<BoundCond>> {
    let mut conditions = build_request_log_filter_conditions(params, true)?;
    conditions.extend(build_request_log_scope_conditions(params));
    Ok(conditions)
}

const REQUEST_LOG_SELECT_COLS: &str = "timestamp, `service`, host, instance_id, event_target, message, request_id, trace_id, span_id, parent_span_id, \
         tenant_id, tenant_code, product_id, supplier_id, supplier_code, channel_id, channel_code, attempt_order, method, protocol, host_header, path, route_template, \
         status_code, duration_us, upstream_host, upstream_status_code, upstream_service_time_us, dependency_wait_us, internal_us, post_response_us, request_bytes, response_bytes, client_ip, xff, user_agent, cache_hit, fallback_used, retry_count, error_code, error_stage, response_flags, \
         error_source, retry_reasons, api_key_id, client_request_id, upstream_request_id, log_file, \
         event_id, biz_fingerprint, request_body_sha256, response_body_sha256, payload_stored, served_by";

/// 构建命中 `request_logs` 完整 7 列排序键的 `FINAL` 精确点查参数化 SQL。
///
/// # Errors
///
/// 输入字段校验失败时返回 `AnalyticsError::Config`（供 HTTP 层映射为 400）。
pub fn build_payload_index_lookup_sql(req: &PayloadIndexLookupRequest) -> Result<BoundCond> {
    let tenant_id =
        validate_uuid_param(req.tenant_id.trim()).map_err(|e| AnalyticsError::Config(e.0))?;
    let product_id =
        validate_scalar_with_max("product_id", &req.product_id, MAX_PAYLOAD_INDEX_ID_BYTES)
            .map_err(|e| AnalyticsError::Config(e.0))?;
    let request_id =
        validate_scalar_with_max("request_id", &req.request_id, MAX_PAYLOAD_INDEX_ID_BYTES)
            .map_err(|e| AnalyticsError::Config(e.0))?;
    let event_id = validate_scalar_with_max("event_id", &req.event_id, MAX_PAYLOAD_INDEX_ID_BYTES)
        .map_err(|e| AnalyticsError::Config(e.0))?;
    let ts_ns =
        req.timestamp_ns.trim().parse::<i64>().map_err(|_| {
            AnalyticsError::Config("timestamp_ns 必须为正整数纳秒时间戳".to_string())
        })?;
    if ts_ns <= 0 {
        return Err(AnalyticsError::Config(
            "timestamp_ns 必须为正整数".to_string(),
        ));
    }
    Ok(BoundCond {
        sql: "SELECT payload_key, payload_stored, biz_fingerprint, \
              request_body_sha256, response_body_sha256, served_by, status_code \
              FROM request_logs FINAL \
              WHERE service = 'mazbri-gateway' \
                AND event_target = 'gateway' \
                AND tenant_id = ? \
                AND product_id = ? \
                AND timestamp = fromUnixTimestamp64Nano(toInt64(?), 'UTC') \
                AND request_id = ? \
                AND event_id = ? \
                AND attempt_order = ? \
              LIMIT 1"
            .to_string(),
        binds: vec![
            BoundValue::Str(tenant_id.to_string()),
            BoundValue::Str(product_id.to_string()),
            BoundValue::I64(ts_ns),
            BoundValue::Str(request_id.to_string()),
            BoundValue::Str(event_id.to_string()),
            BoundValue::U64(u64::from(req.attempt_order)),
        ],
    })
}

/// 是否可安全复用 `req_agg_1m` 预聚合表（网关视角、仅含预聚合维度、3 天保留期内且窗长 ≥ 5 分钟）。
fn can_use_req_agg_1m(params: &RequestLogQueryParams) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if params.event_target != Some(EventTarget::Gateway)
        || params.latest_universe_limit.is_some()
        || !params.filters.is_empty()
        || params.q.as_deref().is_some_and(|s| !s.trim().is_empty())
        || params
            .request_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .trace_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params.path.as_deref().is_some_and(|s| !s.trim().is_empty())
        || params
            .route_template
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .tenant_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .supplier_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .channel_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .client_ip
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .upstream_host
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params.upstream_status_code.is_some()
        || params
            .error_stage
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params
            .response_flags
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || params.status_code.is_some()
    {
        return None;
    }
    let (start, end) = (params.start_time?, params.end_time?);
    let span_secs = (end - start).num_seconds();
    if !(300..=3 * 86_400).contains(&span_secs) {
        return None;
    }
    // 超过 req_agg_1m 3 天 TTL 边界的旧窗口回落明细表。
    if Utc::now().signed_duration_since(start).num_seconds() > 3 * 86_400 - 300 {
        return None;
    }
    Some((start, end))
}

/// 满足预聚合维度条件时直接查 `req_agg_1m` 估算分页总数（毫秒级，避免全表扫 `request_logs`）。
pub fn build_request_logs_agg_count_sql(
    params: &RequestLogQueryParams,
) -> Result<Option<BoundCond>> {
    let Some((start, end)) = can_use_req_agg_1m(params) else {
        return Ok(None);
    };
    let mut conds = vec![
        BoundCond::with_binds(
            "ts_1m >= toStartOfMinute(toDateTime(?, 'UTC'))",
            vec![BoundValue::I64(start.timestamp())],
        ),
        BoundCond::with_binds(
            "ts_1m <= toStartOfMinute(toDateTime(?, 'UTC'))",
            vec![BoundValue::I64(end.timestamp())],
        ),
    ];
    if params.errors_only {
        conds.push(BoundCond::plain(
            "NOT (status_class IN ('2xx', '3xx') AND error_code = '')",
        ));
    }
    push_eq_cond(&mut conds, "tenant_code", params.tenant_code.as_deref())?;
    push_eq_cond(&mut conds, "product_id", params.product_id.as_deref())?;
    push_eq_cond(&mut conds, "supplier_code", params.supplier_code.as_deref())?;
    push_eq_cond(&mut conds, "channel_code", params.channel_code.as_deref())?;
    push_eq_cond(&mut conds, "error_code", params.error_code.as_deref())?;
    let where_clause = build_where_clause(&conds);
    Ok(Some(BoundCond {
        sql: format!(
            "SELECT toUInt64(countMerge(c)) AS total FROM req_agg_1m{}",
            where_clause.sql
        ),
        binds: where_clause.binds,
    }))
}

#[must_use]
pub fn build_request_logs_count_sql(where_clause: &BoundCond) -> BoundCond {
    BoundCond {
        sql: format!(
            "SELECT toUInt64(count()) AS total FROM request_logs{}",
            where_clause.sql
        ),
        binds: where_clause.binds.clone(),
    }
}

/// 两阶段延迟物化 Phase 1：仅扫描 4 个轻量键列按时间倒序定位目标页，避免全表物化 48 列超时。
pub fn build_request_logs_keys_sql(
    where_clause: &BoundCond,
    limit: usize,
    offset: usize,
) -> Result<BoundCond> {
    let limit = validate_numeric_param(i64::saturating_from(limit), 20_000)?;
    let offset = validate_numeric_param(i64::saturating_from(offset), 1_000_000)?;
    let mut binds = where_clause.binds.clone();
    binds.push(BoundValue::I64(limit));
    binds.push(BoundValue::I64(offset));
    Ok(BoundCond {
        sql: format!(
            "SELECT timestamp, request_id, event_target, attempt_order \
             FROM request_logs{} ORDER BY timestamp DESC LIMIT ? OFFSET ?",
            where_clause.sql
        ),
        binds,
    })
}

/// 两阶段延迟物化 Phase 2：按命中的 `request_id` 集合 + 紧缩时间窗回表拉全 48 列（命中 `bloom_filter` + minmax）。
pub fn build_request_logs_by_keys_sql(
    min_ts: &DateTime<Utc>,
    max_ts: &DateTime<Utc>,
    event_target: Option<EventTarget>,
    request_ids: &[String],
) -> Result<BoundCond> {
    if request_ids.is_empty() {
        return Err(SanitizationError("request_ids cannot be empty".to_string()).into());
    }
    let mut conds = vec![
        BoundCond::with_binds(
            "timestamp >= toDateTime64(?, 9, 'UTC')",
            vec![BoundValue::Str(format_utc_ns(min_ts))],
        ),
        BoundCond::with_binds(
            "timestamp <= toDateTime64(?, 9, 'UTC')",
            vec![BoundValue::Str(format_utc_ns(max_ts))],
        ),
    ];
    if let Some(target) = event_target {
        conds.push(event_target_scope_cond(target));
    }
    let placeholders = vec!["?"; request_ids.len()].join(", ");
    let mut id_binds = Vec::with_capacity(request_ids.len());
    for id in request_ids {
        let clean = validate_bound_scalar("request_id", id)?;
        id_binds.push(BoundValue::Str(clean.to_string()));
    }
    conds.push(BoundCond::with_binds(
        format!("request_id IN ({placeholders})"),
        id_binds,
    ));
    let where_clause = build_where_clause(&conds);
    Ok(BoundCond {
        sql: format!(
            "SELECT {REQUEST_LOG_SELECT_COLS} \
             FROM request_logs{} ORDER BY timestamp DESC",
            where_clause.sql
        ),
        binds: where_clause.binds,
    })
}

pub fn build_request_logs_data_sql(
    where_clause: &BoundCond,
    limit: usize,
    offset: usize,
) -> Result<BoundCond> {
    let limit = validate_numeric_param(i64::saturating_from(limit), 20_000)?;
    let offset = validate_numeric_param(i64::saturating_from(offset), 1_000_000)?;
    let mut binds = where_clause.binds.clone();
    binds.push(BoundValue::I64(limit));
    binds.push(BoundValue::I64(offset));
    Ok(BoundCond {
        sql: format!(
            "SELECT {REQUEST_LOG_SELECT_COLS} \
             FROM request_logs{} ORDER BY timestamp DESC LIMIT ? OFFSET ?",
            where_clause.sql
        ),
        binds,
    })
}

/// Latest-N universe: inner takes newest `universe_limit` rows (event-target scoped), outer applies filters.
pub fn build_request_logs_latest_universe_count_sql(
    universe_where: &BoundCond,
    outer_where: &BoundCond,
    universe_limit: usize,
) -> Result<BoundCond> {
    let universe_limit = validate_numeric_param(i64::saturating_from(universe_limit), 20_000)?;
    let mut binds = universe_where.binds.clone();
    binds.push(BoundValue::I64(universe_limit));
    binds.extend(outer_where.binds.iter().cloned());
    Ok(BoundCond {
        sql: format!(
            "SELECT toUInt64(count()) AS total FROM (\
                SELECT {REQUEST_LOG_SELECT_COLS} \
                FROM request_logs{} \
                ORDER BY timestamp DESC LIMIT ?\
             ) AS latest_universe{}",
            universe_where.sql, outer_where.sql
        ),
        binds,
    })
}

pub fn build_request_logs_latest_universe_data_sql(
    universe_where: &BoundCond,
    outer_where: &BoundCond,
    universe_limit: usize,
    limit: usize,
    offset: usize,
) -> Result<BoundCond> {
    let universe_limit = validate_numeric_param(i64::saturating_from(universe_limit), 20_000)?;
    let limit = validate_numeric_param(i64::saturating_from(limit), 20_000)?;
    let offset = validate_numeric_param(i64::saturating_from(offset), 1_000_000)?;
    let mut binds = universe_where.binds.clone();
    binds.push(BoundValue::I64(universe_limit));
    binds.extend(outer_where.binds.iter().cloned());
    binds.push(BoundValue::I64(limit));
    binds.push(BoundValue::I64(offset));
    Ok(BoundCond {
        sql: format!(
            "SELECT {REQUEST_LOG_SELECT_COLS} FROM (\
                SELECT {REQUEST_LOG_SELECT_COLS} \
                FROM request_logs{} \
                ORDER BY timestamp DESC LIMIT ?\
             ) AS latest_universe{} \
             ORDER BY timestamp DESC LIMIT ? OFFSET ?",
            universe_where.sql, outer_where.sql
        ),
        binds,
    })
}

/// 调用量与错误随时间分布：与明细列表共用同一组过滤条件，去全表 `FINAL` 并用 `quantileTDigest` 降低延迟。
#[must_use]
pub fn build_request_logs_histogram_sql(
    where_clause: &BoundCond,
    bucket_seconds: u32,
) -> BoundCond {
    let ts_bucket = if bucket_seconds >= 86_400 {
        format!("toStartOfInterval(timestamp, INTERVAL {bucket_seconds} SECOND, 'Asia/Shanghai')")
    } else {
        format!("toStartOfInterval(timestamp, INTERVAL {bucket_seconds} SECOND)")
    };
    BoundCond {
        sql: format!(
            "SELECT toUnixTimestamp({ts_bucket}) AS ts, \
             toUInt64(count()) AS calls, \
             toUInt64({SQL_COUNT_FAILURES}) AS errors, \
             ifNotFinite(toFloat64(AVG(duration_us)), 0) AS avg_duration_us, \
             ifNotFinite(toFloat64(quantileTDigest(0.95)(duration_us)), 0) AS p95_duration_us \
             FROM request_logs{} GROUP BY ts ORDER BY ts",
            where_clause.sql
        ),
        binds: where_clause.binds.clone(),
    }
}

/// 批量定位一组 `trace_id` 在 `otel_traces_trace_id_ts` 中的起止时间窗。
pub fn build_trace_stage_bounds_sql(trace_ids: &[String]) -> Result<BoundCond> {
    if trace_ids.is_empty() {
        return Err(SanitizationError("trace_ids cannot be empty".to_string()).into());
    }
    let mut binds = Vec::with_capacity(trace_ids.len());
    for id in trace_ids {
        let clean = crate::clickhouse::traces::validate_trace_id(id).map_err(SanitizationError)?;
        binds.push(BoundValue::Str(clean));
    }
    let placeholders = vec!["?"; binds.len()].join(", ");
    Ok(BoundCond {
        sql: format!(
            "SELECT toUInt64(count()) AS cnt, \
                    toInt64(toUnixTimestamp(min(start))) AS min_s, \
                    toInt64(toUnixTimestamp(max(end))) AS max_s \
             FROM otel_traces_trace_id_ts \
             WHERE trace_id IN ({placeholders})"
        ),
        binds,
    })
}

/// 按 `trace_id` 与分区裁剪窗口读取网关及 Bypass 阶段 Span。
pub fn build_request_stages_sql(trace_ids: &[String], min_s: i64, max_s: i64) -> Result<BoundCond> {
    if trace_ids.is_empty() {
        return Err(SanitizationError("trace_ids cannot be empty".to_string()).into());
    }
    let mut binds = Vec::with_capacity(trace_ids.len() + 2);
    for id in trace_ids {
        let clean = crate::clickhouse::traces::validate_trace_id(id).map_err(SanitizationError)?;
        binds.push(BoundValue::Str(clean));
    }
    let placeholders = vec!["?"; binds.len()].join(", ");
    binds.push(BoundValue::I64(min_s));
    binds.push(BoundValue::I64(max_s));
    Ok(BoundCond {
        sql: format!(
            "SELECT trace_id, service_name, span_name, status_code, status_message, \
                    toUnixTimestamp64Nano(timestamp) AS start_ns, duration_ns, span_attributes \
             FROM otel_traces \
             WHERE trace_id IN ({placeholders}) \
               AND timestamp >= toDateTime(?, 'UTC') AND timestamp <= toDateTime(?, 'UTC') \
               AND service_name IN ('mazbri-gateway', 'mazbri-bypass') \
               AND span_name IN ( \
                   'auth', 'ratelimit', 'ratelimit_inner', 'check_channel_rate_limit', 'balance_check', 'idempotency', \
                   'transport', 'request_prepare', 'product_detail_lookup', 'route_match', \
                   'response_cache', 'upstream', 'upstream.attempt', 'egress_build', 'egress_build#retry', \
                   'upstream_auth', 'upstream_auth#retry', 'upstream_wire', 'upstream_wire#retry', \
                   'response_decode', 'response_serialize', 'response_encrypt', 'post_response' \
               ) \
             ORDER BY timestamp ASC \
             LIMIT {MAX_STAGE_ROWS}"
        ),
        binds,
    })
}

/// 单次阶段查询返回的最大行数。
pub const MAX_STAGE_ROWS: usize = 2_000;

/// 起止对齐 UTC 整点时，上游用量统一读取 `upstream_agg_1h` 预聚合表（与历史结算及回填口径保持一致）。
#[must_use]
const fn use_upstream_hourly_rollup(start_unix: i64, end_unix: i64) -> bool {
    start_unix.rem_euclid(3_600) == 0 && end_unix.rem_euclid(3_600) == 0
}

/// 上游用量汇总查询参数（`[start, end)` UTC）。
#[derive(Debug, Clone, Copy)]
pub struct UpstreamUsageSummaryParams<'a> {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub supplier_code: Option<&'a str>,
    pub channel_code: Option<&'a str>,
    pub supplier_id: Option<&'a str>,
    pub channel_id: Option<&'a str>,
}

/// Upstream (supplier-side) usage summary (`[start, end)` UTC, `.bind(...)`).
pub fn build_upstream_usage_summary_bound(
    params: &UpstreamUsageSummaryParams<'_>,
) -> Result<BoundCond> {
    let UpstreamUsageSummaryParams {
        start,
        end,
        supplier_code,
        channel_code,
        supplier_id,
        channel_id,
    } = *params;
    let rollup = start.timestamp_subsec_nanos() == 0
        && end.timestamp_subsec_nanos() == 0
        && use_upstream_hourly_rollup(start.timestamp(), end.timestamp());
    let mut conds = if rollup {
        vec![
            "ts_1h >= toDateTime(?, 'UTC')",
            "ts_1h < toDateTime(?, 'UTC')",
        ]
    } else {
        vec![
            "service = 'mazbri-bypass'",
            "event_target = 'bypass'",
            "timestamp >= toDateTime64(?, 9, 'UTC')",
            "timestamp < toDateTime64(?, 9, 'UTC')",
        ]
    };
    let mut binds = if rollup {
        vec![
            BoundValue::I64(start.timestamp()),
            BoundValue::I64(end.timestamp()),
        ]
    } else {
        vec![
            BoundValue::Str(format_utc_ns(&start)),
            BoundValue::Str(format_utc_ns(&end)),
        ]
    };
    let mut push_opt = |col: &'static str, raw: Option<&str>| -> Result<()> {
        if let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = validate_bound_scalar(col, v)?;
            conds.push(match col {
                "supplier_code" => "supplier_code = ?",
                "channel_code" => "channel_code = ?",
                "supplier_id" => "supplier_id = ?",
                "channel_id" => "channel_id = ?",
                _ => unreachable!(),
            });
            binds.push(BoundValue::Str(clean.to_string()));
        }
        Ok(())
    };
    push_opt("supplier_code", supplier_code)?;
    push_opt("channel_code", channel_code)?;
    push_opt("supplier_id", supplier_id)?;
    push_opt("channel_id", channel_id)?;
    let where_clause = conds.join(" AND ");
    let sql = if rollup {
        format!(
            "SELECT \
                supplier_id, toString(supplier_code) AS supplier_code, \
                channel_id, toString(channel_code) AS channel_code, \
                toUInt64(sum(total_calls)) AS total_calls, \
                toUInt64(sum(success_calls)) AS success_calls, \
                toUInt64(sum(failed_calls)) AS failed_calls, \
                toUInt64(sum(total_payload_bytes)) AS total_payload_bytes, \
                toUInt64(intDiv(sum(total_duration_us), 1000)) AS total_latency_ms \
             FROM upstream_agg_1h \
             WHERE {where_clause} \
             GROUP BY supplier_id, supplier_code, channel_id, channel_code"
        )
    } else {
        format!(
            "SELECT \
                supplier_id, supplier_code, channel_id, channel_code, \
                toUInt64(count()) AS total_calls, \
                toUInt64({SQL_COUNT_SUCCESSES}) AS success_calls, \
                toUInt64({SQL_COUNT_FAILURES}) AS failed_calls, \
                toUInt64(sum(request_bytes + response_bytes)) AS total_payload_bytes, \
                toUInt64(intDiv(sum(duration_us), 1000)) AS total_latency_ms \
             FROM request_logs FINAL \
             WHERE {where_clause} \
             GROUP BY supplier_id, supplier_code, channel_id, channel_code"
        )
    };
    Ok(BoundCond { sql, binds })
}

/// 窗口 `[start, end)`（Unix 秒，UTC）内全量有调用去重 `product_id` 集合（走预聚合表 `req_agg_1m` / `req_agg_1h`）。
/// 当跨度超过 24h 或起点早于 `req_agg_1m` 3 天 TTL 安全边界时切换 `req_agg_1h`。
#[must_use]
pub const fn build_active_products_sql_for_span(
    start_unix: i64,
    end_unix: i64,
    now_unix: i64,
) -> &'static str {
    let span_secs = end_unix.saturating_sub(start_unix);
    let age_secs = now_unix.saturating_sub(start_unix);
    if span_secs <= 86_400 && age_secs <= 3 * 86_400 - 300 {
        "SELECT DISTINCT toString(product_id) AS product_id \
         FROM req_agg_1m \
         WHERE product_id != '' \
           AND ts_1m >= toStartOfMinute(toDateTime(?, 'UTC')) \
           AND ts_1m <= toStartOfMinute(toDateTime(?, 'UTC'))"
    } else {
        "SELECT DISTINCT toString(product_id) AS product_id \
         FROM req_agg_1h \
         WHERE product_id != '' \
           AND ts_1h >= toStartOfHour(toDateTime(?, 'UTC')) \
           AND ts_1h <= toStartOfHour(toDateTime(?, 'UTC'))"
    }
}

/// 按整点小时（UTC）分桶的上游用量聚合 SQL（左闭右开 `[start_unix, end_unix)` + 原生 `.bind(...)`）。
pub fn build_upstream_hourly_usage_bound(
    start_unix: i64,
    end_unix: i64,
    supplier_id: Option<&str>,
    channel_id: Option<&str>,
) -> Result<BoundCond> {
    let rollup = use_upstream_hourly_rollup(start_unix, end_unix);
    let mut conds = if rollup {
        vec![
            "ts_1h >= toDateTime(?, 'UTC')",
            "ts_1h < toDateTime(?, 'UTC')",
        ]
    } else {
        vec![
            "service = 'mazbri-bypass'",
            "event_target = 'bypass'",
            "timestamp >= toDateTime(?, 'UTC')",
            "timestamp < toDateTime(?, 'UTC')",
        ]
    };
    let mut binds = vec![BoundValue::I64(start_unix), BoundValue::I64(end_unix)];
    if let Some(si) = supplier_id.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_uuid_param(si)?;
        conds.push("supplier_id = ?");
        binds.push(BoundValue::Str(validated.to_string()));
    }
    if let Some(ci) = channel_id.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_uuid_param(ci)?;
        conds.push("channel_id = ?");
        binds.push(BoundValue::Str(validated.to_string()));
    }
    let where_clause = conds.join(" AND ");
    let sql = if rollup {
        format!(
            "SELECT \
                toUnixTimestamp(ts_1h) AS window_start_unix, \
                supplier_id, toString(supplier_code) AS supplier_code, \
                channel_id, toString(channel_code) AS channel_code, \
                toUInt64(sum(total_calls)) AS total_calls, \
                toUInt64(sum(success_calls)) AS success_calls, \
                toUInt64(sum(failed_calls)) AS failed_calls, \
                toUInt64(sum(total_payload_bytes)) AS total_payload_bytes, \
                toUInt64(intDiv(sum(total_duration_us), 1000)) AS total_latency_ms \
             FROM upstream_agg_1h \
             WHERE {where_clause} \
             GROUP BY window_start_unix, supplier_id, supplier_code, channel_id, channel_code \
             ORDER BY window_start_unix ASC"
        )
    } else {
        format!(
            "SELECT \
                toUnixTimestamp(toStartOfHour(timestamp, 'UTC')) AS window_start_unix, \
                supplier_id, supplier_code, channel_id, channel_code, \
                toUInt64(count()) AS total_calls, \
                toUInt64({SQL_COUNT_SUCCESSES}) AS success_calls, \
                toUInt64({SQL_COUNT_FAILURES}) AS failed_calls, \
                toUInt64(sum(request_bytes + response_bytes)) AS total_payload_bytes, \
                toUInt64(intDiv(sum(duration_us), 1000)) AS total_latency_ms \
             FROM request_logs FINAL \
             WHERE {where_clause} \
             GROUP BY window_start_unix, supplier_id, supplier_code, channel_id, channel_code \
             ORDER BY window_start_unix ASC"
        )
    };
    Ok(BoundCond { sql, binds })
}

#[cfg(test)]
mod upstream_usage_sql_tests {
    use super::{
        BoundValue, UpstreamUsageSummaryParams, build_upstream_hourly_usage_bound,
        build_upstream_usage_summary_bound,
    };
    use chrono::DateTime;

    fn squash(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn reads_deduplicated_bypass_rows_and_binds_backslash_safely() {
        let start = DateTime::from_timestamp(1_700_000_000, 0).expect("start");
        let end = DateTime::from_timestamp(1_700_003_600, 0).expect("end");
        let bound = build_upstream_usage_summary_bound(&UpstreamUsageSummaryParams {
            start,
            end,
            supplier_code: Some("test\\"),
            channel_code: Some("ch?x=1"),
            supplier_id: Some("s1"),
            channel_id: None,
        })
        .expect("bound");
        let sql = squash(&bound.sql);
        assert!(sql.contains(
            "FROM request_logs FINAL WHERE service = 'mazbri-bypass' AND event_target = 'bypass'"
        ));
        assert!(sql.contains("timestamp >= toDateTime64(?, 9, 'UTC')"));
        assert!(sql.contains("timestamp < toDateTime64(?, 9, 'UTC')"));
        assert!(sql.contains("supplier_code = ? AND channel_code = ? AND supplier_id = ?"));
        assert!(!sql.contains("test\\"));
        assert_eq!(bound.binds.len(), 5);
        assert_eq!(bound.binds[2], BoundValue::Str("test\\".to_string()));
        assert_eq!(bound.binds[3], BoundValue::Str("ch?x=1".to_string()));
    }

    #[test]
    fn hourly_usage_groups_by_utc_hour_and_deduplicates_bypass() {
        let bound = build_upstream_hourly_usage_bound(
            1_700_000_000,
            1_700_003_600,
            Some("00000000-0000-0000-0000-000000000001"),
            None,
        )
        .expect("bound");
        let sql = squash(&bound.sql);
        assert!(
            sql.contains("toUnixTimestamp(toStartOfHour(timestamp, 'UTC')) AS window_start_unix")
        );
        assert!(sql.contains(
            "FROM request_logs FINAL WHERE service = 'mazbri-bypass' AND event_target = 'bypass' \
             AND timestamp >= toDateTime(?, 'UTC') \
             AND timestamp < toDateTime(?, 'UTC') \
             AND supplier_id = ? \
             GROUP BY window_start_unix, supplier_id, supplier_code, channel_id, channel_code"
        ));
        assert_eq!(bound.binds.len(), 3);
    }

    #[test]
    fn active_products_sql_uses_preagg_no_topn_limit_and_window() {
        let now = 1_700_000_000_i64;
        let short_sql = squash(super::build_active_products_sql_for_span(
            now - 3600,
            now,
            now,
        ));
        assert!(
            short_sql
                .contains("SELECT DISTINCT toString(product_id) AS product_id FROM req_agg_1m")
        );
        assert!(short_sql.contains("ts_1m >= toStartOfMinute(toDateTime(?, 'UTC'))"));
        assert!(!short_sql.to_uppercase().contains("LIMIT"));

        let long_sql = squash(super::build_active_products_sql_for_span(
            now - 100_000,
            now,
            now,
        ));
        assert!(
            long_sql.contains("SELECT DISTINCT toString(product_id) AS product_id FROM req_agg_1h")
        );
        assert!(long_sql.contains("ts_1h >= toStartOfHour(toDateTime(?, 'UTC'))"));
        assert!(!long_sql.to_uppercase().contains("LIMIT"));

        // 4 days ago 24h window must route to req_agg_1h instead of expired req_agg_1m.
        let old_start = now - 4 * 86_400;
        let old_short_sql = squash(super::build_active_products_sql_for_span(
            old_start,
            old_start + 86_400,
            now,
        ));
        assert!(
            old_short_sql
                .contains("SELECT DISTINCT toString(product_id) AS product_id FROM req_agg_1h")
        );
    }

    #[test]
    fn aligned_upstream_usage_routes_to_hourly_rollup_within_and_beyond_retention() {
        let start = 1_700_006_400_i64;
        // Recent 3-hour UTC-aligned window (within 7d retention) must route to upstream_agg_1h.
        let recent_end = start + 3 * 3_600;
        let recent_hourly =
            build_upstream_hourly_usage_bound(start, recent_end, None, None).expect("recent");
        assert!(squash(&recent_hourly.sql).contains("FROM upstream_agg_1h"));
        let recent_summary = build_upstream_usage_summary_bound(&UpstreamUsageSummaryParams {
            start: DateTime::from_timestamp(start, 0).expect("s"),
            end: DateTime::from_timestamp(recent_end, 0).expect("e"),
            supplier_code: Some("sup1"),
            channel_code: None,
            supplier_id: None,
            channel_id: None,
        })
        .expect("recent summary");
        assert!(squash(&recent_summary.sql).contains("FROM upstream_agg_1h"));

        // Long 30-day aligned window also routes to upstream_agg_1h.
        let end = start + 30 * 86_400;
        let hourly = build_upstream_hourly_usage_bound(start, end, None, None).expect("hourly");
        assert!(squash(&hourly.sql).contains("FROM upstream_agg_1h"));
        let summary = build_upstream_usage_summary_bound(&UpstreamUsageSummaryParams {
            start: DateTime::from_timestamp(start, 0).expect("s"),
            end: DateTime::from_timestamp(end, 0).expect("e"),
            supplier_code: Some("sup1"),
            channel_code: None,
            supplier_id: None,
            channel_id: None,
        })
        .expect("summary");
        assert!(squash(&summary.sql).contains("FROM upstream_agg_1h"));

        // Sub-second timestamp falls back to request_logs FINAL with bypass service prefix.
        let fractional = build_upstream_usage_summary_bound(&UpstreamUsageSummaryParams {
            start: DateTime::from_timestamp(start, 1).expect("s"),
            end: DateTime::from_timestamp(recent_end, 0).expect("e"),
            supplier_code: None,
            channel_code: None,
            supplier_id: None,
            channel_id: None,
        })
        .expect("fractional");
        assert!(squash(&fractional.sql).contains(
            "FROM request_logs FINAL WHERE service = 'mazbri-bypass' AND event_target = 'bypass'"
        ));
    }
}

#[cfg(test)]
mod call_search_sql_tests {
    use super::{
        BoundCond, BoundValue, EventTarget, MAX_STAGE_ROWS, RequestLogQueryParams,
        build_request_log_scope_conditions, build_request_logs_by_keys_sql,
        build_request_logs_histogram_sql, build_request_stages_sql, build_trace_stage_bounds_sql,
        build_where_clause,
    };
    use chrono::DateTime;

    #[test]
    fn scope_and_by_keys_sql_include_service_pk_prefix_for_gateway_and_bypass() {
        let make_params = |event_target| RequestLogQueryParams {
            start_time: None,
            end_time: None,
            q: None,
            request_id: None,
            trace_id: None,
            tenant_id: None,
            tenant_code: None,
            product_id: None,
            supplier_id: None,
            supplier_code: None,
            channel_id: None,
            channel_code: None,
            path: None,
            route_template: None,
            client_ip: None,
            upstream_host: None,
            upstream_status_code: None,
            error_code: None,
            error_stage: None,
            response_flags: None,
            status_code: None,
            event_target,
            filters: Vec::new(),
            latest_universe_limit: None,
            errors_only: false,
            limit: 20,
            offset: 0,
        };
        let min_ts = DateTime::from_timestamp(1_700_000_000, 0).expect("min");
        let max_ts = DateTime::from_timestamp(1_700_000_060, 0).expect("max");
        let ids = vec!["req-1".to_string()];

        let gw_scope = build_where_clause(&build_request_log_scope_conditions(&make_params(Some(
            EventTarget::Gateway,
        ))));
        assert_eq!(
            gw_scope.sql,
            " WHERE service = 'mazbri-gateway' AND event_target = ?"
        );
        assert_eq!(gw_scope.binds, vec![BoundValue::Str("gateway".to_string())]);
        let gw_keys =
            build_request_logs_by_keys_sql(&min_ts, &max_ts, Some(EventTarget::Gateway), &ids)
                .expect("gw keys");
        assert!(
            gw_keys
                .sql
                .contains("service = 'mazbri-gateway' AND event_target = ?")
        );

        let bp_scope = build_where_clause(&build_request_log_scope_conditions(&make_params(Some(
            EventTarget::Bypass,
        ))));
        assert_eq!(
            bp_scope.sql,
            " WHERE service = 'mazbri-bypass' AND event_target = ?"
        );
        assert_eq!(bp_scope.binds, vec![BoundValue::Str("bypass".to_string())]);
        let bp_keys =
            build_request_logs_by_keys_sql(&min_ts, &max_ts, Some(EventTarget::Bypass), &ids)
                .expect("bp keys");
        assert!(
            bp_keys
                .sql
                .contains("service = 'mazbri-bypass' AND event_target = ?")
        );

        let bill_scope = build_where_clause(&build_request_log_scope_conditions(&make_params(
            Some(EventTarget::Billing),
        )));
        assert_eq!(bill_scope.sql, " WHERE event_target = ?");
        assert!(!bill_scope.sql.contains("service ="));

        let none_scope =
            build_where_clause(&build_request_log_scope_conditions(&make_params(None)));
        assert_eq!(none_scope.sql, "");
        let none_keys =
            build_request_logs_by_keys_sql(&min_ts, &max_ts, None, &ids).expect("none keys");
        assert!(!none_keys.sql.contains("service ="));
        assert!(!none_keys.sql.contains("event_target ="));
    }

    #[test]
    fn histogram_counts_calls_and_errors_per_bucket() {
        let where_clause = BoundCond::with_binds(
            " WHERE event_target = ?",
            vec![BoundValue::Str("gateway".to_string())],
        );
        let bound = build_request_logs_histogram_sql(&where_clause, 60);
        assert!(bound.sql.contains("INTERVAL 60 SECOND"));
        assert!(
            bound.sql.contains("countIf(NOT ("),
            "直方图错误须对齐 SQL_IS_FAILURE: {}",
            bound.sql
        );
        assert!(!bound.sql.contains("(empty)"));
        assert!(
            bound
                .sql
                .contains("ifNotFinite(toFloat64(AVG(duration_us)), 0) AS avg_duration_us")
        );
        assert!(bound.sql.contains(
            "ifNotFinite(toFloat64(quantileTDigest(0.95)(duration_us)), 0) AS p95_duration_us"
        ));
        assert!(
            bound
                .sql
                .contains("FROM request_logs WHERE event_target = ? GROUP BY ts")
        );
    }

    #[test]
    fn stages_sql_binds_trace_ids_and_prunes_window() {
        let tid1 = "0123456789abcdef0123456789abcdef".to_string();
        let tid2 = "fedcba9876543210fedcba9876543210".to_string();
        let ids = vec![tid1.clone(), tid2.clone()];
        let bounds = build_trace_stage_bounds_sql(&ids).expect("bounds");
        assert!(bounds.sql.contains("FROM otel_traces_trace_id_ts"));
        let bound = build_request_stages_sql(&ids, 1_700_000_000, 1_700_000_060).expect("stages");
        assert!(bound.sql.contains("FROM otel_traces"));
        assert!(bound.sql.contains("WHERE trace_id IN (?, ?)"));
        assert!(bound.sql.contains(&format!("LIMIT {MAX_STAGE_ROWS}")));
        assert_eq!(
            bound.binds,
            vec![
                BoundValue::Str(tid1),
                BoundValue::Str(tid2),
                BoundValue::I64(1_700_000_000),
                BoundValue::I64(1_700_000_060),
            ]
        );
        assert!(build_request_stages_sql(&[], 0, 1).is_err());
        assert!(build_request_stages_sql(&["bad_trace".to_string()], 0, 1).is_err());
    }

    #[test]
    fn regular_request_log_select_cols_exclude_payload_key_and_include_vault_summary() {
        assert!(!super::REQUEST_LOG_SELECT_COLS.contains("payload_key"));
        assert!(super::REQUEST_LOG_SELECT_COLS.ends_with(
            "event_id, biz_fingerprint, request_body_sha256, response_body_sha256, payload_stored, served_by"
        ));
    }

    #[test]
    fn payload_index_lookup_sql_hits_all_seven_sort_keys_with_final_and_int64_ns() {
        let req = super::PayloadIndexLookupRequest {
            tenant_id: "00000000-0000-0000-0000-000000000001".to_string(),
            product_id: "prod-1".to_string(),
            timestamp_ns: "1797123456789012345".to_string(),
            request_id: "req-1".to_string(),
            event_id: "evt-1".to_string(),
            attempt_order: 2,
        };
        let bound = super::build_payload_index_lookup_sql(&req).expect("valid lookup");
        assert!(bound.sql.contains("FROM request_logs FINAL"));
        assert!(bound.sql.contains("service = 'mazbri-gateway'"));
        assert!(bound.sql.contains("event_target = 'gateway'"));
        assert!(
            bound
                .sql
                .contains("timestamp = fromUnixTimestamp64Nano(toInt64(?), 'UTC')")
        );
        assert!(bound.sql.contains("tenant_id = ?"));
        assert!(bound.sql.contains("product_id = ?"));
        assert!(bound.sql.contains("request_id = ?"));
        assert!(bound.sql.contains("event_id = ?"));
        assert!(bound.sql.contains("attempt_order = ?"));
        assert!(bound.sql.contains("LIMIT 1"));
        assert_eq!(
            bound.binds,
            vec![
                BoundValue::Str("00000000-0000-0000-0000-000000000001".to_string()),
                BoundValue::Str("prod-1".to_string()),
                BoundValue::I64(1_797_123_456_789_012_345),
                BoundValue::Str("req-1".to_string()),
                BoundValue::Str("evt-1".to_string()),
                BoundValue::U64(2),
            ]
        );

        let mut bad_uuid = req.clone();
        bad_uuid.tenant_id = "not-a-uuid".to_string();
        assert!(super::build_payload_index_lookup_sql(&bad_uuid).is_err());

        for bad_ts in ["", "0", "-100", "abc"] {
            let mut bad = req.clone();
            bad.timestamp_ns = bad_ts.to_string();
            assert!(
                super::build_payload_index_lookup_sql(&bad).is_err(),
                "expected {bad_ts} to fail"
            );
        }

        for bad_evt in ["", "a\nb", &"x".repeat(129)] {
            let mut bad = req.clone();
            bad.event_id = bad_evt.to_string();
            assert!(super::build_payload_index_lookup_sql(&bad).is_err());
        }
    }
}
