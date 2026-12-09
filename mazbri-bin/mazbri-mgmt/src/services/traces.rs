//! Trace 页面：analytics trace 接口转发，以及按 `request_id` 关联计费流水（`usage_outbox` → `usage_records`）。
use crate::analytics_client::AnalyticsHttpClient;
use crate::response::ApiResponse;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// 单次计费流水查询最多关联的请求数。
const MAX_BILLING_REQUESTS: usize = 50;
/// Trace 计费流水查询允许的最大时间窗跨度（秒，2 小时）。
const MAX_BILLING_WINDOW_SECS: i64 = 7_200;
/// 未传起止时间时默认回溯窗口（秒，1 小时；严禁回溯 7 天全扫）。
const DEFAULT_BILLING_LOOKBACK_SECS: i64 = 3_600;

/// `GET /stats/traces/search` 参数（原样转发给 analytics）。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceSearchParams {
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub end: Option<i64>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub tenant_code: Option<String>,
    #[serde(default)]
    pub product_id: Option<String>,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub min_duration_ms: Option<u64>,
    #[serde(default)]
    pub max_duration_ms: Option<u64>,
    #[serde(default)]
    pub errors_only: Option<bool>,
    #[serde(default)]
    pub include_internal: Option<bool>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub page_size: Option<u32>,
}

/// 详情 / 依赖图的时间窗参数（Unix 秒）。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceWindowParams {
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub end: Option<i64>,
}

fn push<T: ToString>(out: &mut Vec<(&'static str, String)>, key: &'static str, v: Option<T>) {
    if let Some(v) = v {
        let s = v.to_string();
        let s = s.trim();
        if !s.is_empty() {
            out.push((key, s.to_string()));
        }
    }
}

fn search_params(p: &TraceSearchParams) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    push(&mut out, "start", p.start);
    push(&mut out, "end", p.end);
    push(&mut out, "trace_id", p.trace_id.as_deref());
    push(&mut out, "request_id", p.request_id.as_deref());
    push(&mut out, "tenant_code", p.tenant_code.as_deref());
    push(&mut out, "product_id", p.product_id.as_deref());
    push(&mut out, "service", p.service.as_deref());
    push(&mut out, "min_duration_ms", p.min_duration_ms);
    push(&mut out, "max_duration_ms", p.max_duration_ms);
    push(&mut out, "errors_only", p.errors_only.filter(|v| *v));
    push(
        &mut out,
        "include_internal",
        p.include_internal.filter(|v| *v),
    );
    push(&mut out, "page", p.page);
    push(&mut out, "page_size", p.page_size);
    out
}

fn window_params(p: &TraceWindowParams) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    push(&mut out, "start", p.start);
    push(&mut out, "end", p.end);
    out
}

/// 透传 analytics 结果：成功包成 `ApiResponse`，失败走 [`crate::analytics_client::AnalyticsError::into_response`]。
async fn forward(
    client: &AnalyticsHttpClient,
    path: &str,
    params: &[(&str, String)],
    what: &str,
) -> axum::response::Response {
    match client.traces(path, params).await {
        Ok(data) => ApiResponse::ok(data).into_response(),
        Err(e) => e.into_response(what),
    }
}

pub async fn search(
    client: &AnalyticsHttpClient,
    params: &TraceSearchParams,
) -> axum::response::Response {
    forward(client, "/search", &search_params(params), "trace 检索").await
}

pub async fn detail(
    client: &AnalyticsHttpClient,
    trace_id: &str,
    params: &TraceWindowParams,
) -> axum::response::Response {
    let id = trace_id.trim();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return ApiResponse::err(StatusCode::BAD_REQUEST, "trace_id 格式无效");
    }
    forward(
        client,
        &format!("/{id}"),
        &window_params(params),
        "trace 详情查询",
    )
    .await
}

pub async fn services(
    client: &AnalyticsHttpClient,
    params: &TraceWindowParams,
) -> axum::response::Response {
    forward(
        client,
        "/services",
        &window_params(params),
        "trace 服务列表查询",
    )
    .await
}

/// `GET /stats/traces/billing` 参数：逗号分隔的 `request_id`，可选 `tenant_ids`（UUID 列表）与 `[start, end]` Unix 秒窗口。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceBillingParams {
    pub request_ids: String,
    #[serde(default)]
    pub tenant_ids: Option<String>,
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub end: Option<i64>,
}

/// 一条请求的计费流水（outbox 事件与落账记录）。
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct TraceBillingRow {
    pub request_id: String,
    pub event_id: Uuid,
    pub outbox_status: String,
    pub retry_count: i32,
    pub error_message: Option<String>,
    pub trace_parent: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub processed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub usage_record_id: Option<i64>,
    pub product_id: Option<String>,
    pub billable_units: Option<i64>,
    pub billable_amount: Option<String>,
    pub charge_status: Option<String>,
    pub charged_at: Option<chrono::DateTime<chrono::Utc>>,
    pub recorded_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn parse_request_ids(raw: &str) -> Result<Vec<String>, String> {
    let ids = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() > 128 {
                Err(format!("request_id 长度超限: {s}"))
            } else {
                Ok(s.to_string())
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        return Err("需要 request_ids".to_string());
    }
    if ids.len() > MAX_BILLING_REQUESTS {
        return Err(format!("request_ids 最多 {MAX_BILLING_REQUESTS} 个"));
    }
    Ok(ids)
}

fn parse_tenant_ids(raw: Option<&str>) -> Result<Vec<Uuid>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let id = Uuid::parse_str(item).map_err(|_| format!("tenant_id 格式无效: {item}"))?;
        if !out.contains(&id) {
            out.push(id);
        }
        if out.len() > MAX_BILLING_REQUESTS {
            return Err(format!("tenant_ids 最多 {MAX_BILLING_REQUESTS} 个"));
        }
    }
    Ok(out)
}

fn resolve_billing_window(
    start: Option<i64>,
    end: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>), String> {
    let (start_ts, end_ts) = match (start, end) {
        (None, None) => {
            let now_ts = now.timestamp();
            (now_ts.saturating_sub(DEFAULT_BILLING_LOOKBACK_SECS), now_ts)
        }
        (Some(s), Some(e)) => (s, e),
        (Some(s), None) => (s, s.saturating_add(DEFAULT_BILLING_LOOKBACK_SECS)),
        (None, Some(e)) => (e.saturating_sub(DEFAULT_BILLING_LOOKBACK_SECS), e),
    };
    if end_ts <= start_ts {
        return Err("end 必须大于 start".to_string());
    }
    if end_ts.saturating_sub(start_ts) > MAX_BILLING_WINDOW_SECS {
        return Err(format!(
            "查询时间窗跨度不能超过 {MAX_BILLING_WINDOW_SECS} 秒"
        ));
    }
    let start_dt = chrono::DateTime::<chrono::Utc>::from_timestamp(start_ts, 0)
        .ok_or_else(|| "start 时间戳无效".to_string())?;
    let end_dt = chrono::DateTime::<chrono::Utc>::from_timestamp(end_ts, 0)
        .ok_or_else(|| "end 时间戳无效".to_string())?;
    Ok((start_dt, end_dt))
}

const TRACE_BILLING_SQL_WITH_TENANTS: &str = "SELECT * FROM ( \
    SELECT COALESCE(r.request_id, o.request_id) AS request_id, \
           COALESCE(r.event_id, o.event_id) AS event_id, \
           COALESCE(o.status::text, 'processed') AS outbox_status, \
           COALESCE(o.retry_count, 0) AS retry_count, \
           o.error_message, o.trace_parent, \
           COALESCE(o.created_at, r.recorded_at) AS created_at, \
           COALESCE(o.processed_at, r.recorded_at) AS processed_at, \
           r.id AS usage_record_id, COALESCE(r.product_id, o.product_id) AS product_id, \
           r.billable_units, r.billable_amount::text AS billable_amount, \
           r.charge_status, r.charged_at, r.recorded_at \
    FROM usage_records r \
    LEFT JOIN usage_outbox o ON o.event_id = r.event_id \
    WHERE r.tenant_id = ANY($4) \
      AND r.recorded_at >= $2 AND r.recorded_at <= $3 \
      AND r.request_id = ANY($1) \
    UNION ALL \
    SELECT o.request_id, o.event_id, o.status::text AS outbox_status, \
           o.retry_count, o.error_message, o.trace_parent, \
           o.created_at, o.processed_at, \
           NULL::bigint AS usage_record_id, o.product_id, \
           o.billable_units, o.billable_amount::text AS billable_amount, \
           NULL::varchar AS charge_status, NULL::timestamptz AS charged_at, \
           NULL::timestamptz AS recorded_at \
    FROM usage_outbox o \
    WHERE o.request_id = ANY($1) \
      AND NOT EXISTS ( \
          SELECT 1 FROM usage_records r \
          WHERE r.recorded_at >= $2 - INTERVAL '24 hours' \
            AND r.recorded_at <= $3 + INTERVAL '24 hours' \
            AND r.event_id = o.event_id \
      ) \
 ) combined ORDER BY created_at";

const TRACE_BILLING_SQL_WITHOUT_TENANTS: &str = "SELECT * FROM ( \
    SELECT COALESCE(r.request_id, o.request_id) AS request_id, \
           COALESCE(r.event_id, o.event_id) AS event_id, \
           COALESCE(o.status::text, 'processed') AS outbox_status, \
           COALESCE(o.retry_count, 0) AS retry_count, \
           o.error_message, o.trace_parent, \
           COALESCE(o.created_at, r.recorded_at) AS created_at, \
           COALESCE(o.processed_at, r.recorded_at) AS processed_at, \
           r.id AS usage_record_id, COALESCE(r.product_id, o.product_id) AS product_id, \
           r.billable_units, r.billable_amount::text AS billable_amount, \
           r.charge_status, r.charged_at, r.recorded_at \
    FROM usage_records r \
    LEFT JOIN usage_outbox o ON o.event_id = r.event_id \
    WHERE r.recorded_at >= $2 AND r.recorded_at <= $3 \
      AND r.request_id = ANY($1) \
    UNION ALL \
    SELECT o.request_id, o.event_id, o.status::text AS outbox_status, \
           o.retry_count, o.error_message, o.trace_parent, \
           o.created_at, o.processed_at, \
           NULL::bigint AS usage_record_id, o.product_id, \
           o.billable_units, o.billable_amount::text AS billable_amount, \
           NULL::varchar AS charge_status, NULL::timestamptz AS charged_at, \
           NULL::timestamptz AS recorded_at \
    FROM usage_outbox o \
    WHERE o.request_id = ANY($1) \
      AND NOT EXISTS ( \
          SELECT 1 FROM usage_records r \
          WHERE r.recorded_at >= $2 - INTERVAL '24 hours' \
            AND r.recorded_at <= $3 + INTERVAL '24 hours' \
            AND r.event_id = o.event_id \
      ) \
 ) combined ORDER BY created_at";

const fn build_trace_billing_sql(has_tenant_ids: bool) -> &'static str {
    if has_tenant_ids {
        TRACE_BILLING_SQL_WITH_TENANTS
    } else {
        TRACE_BILLING_SQL_WITHOUT_TENANTS
    }
}

/// 当所有 `request_ids` 均为 `UUIDv7` 且时间戳落在 `[win_start, win_end]` 内时，
/// 将未指定 `tenant_ids` 的 `usage_records` 扫描边界收紧至 `[min_v7 - 60s, max_v7 + 120s]`。
fn tighten_window_from_uuidv7(
    ids: &[String],
    win_start: chrono::DateTime<chrono::Utc>,
    win_end: chrono::DateTime<chrono::Utc>,
) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
    if ids.is_empty() {
        return (win_start, win_end);
    }
    let mut min_v7: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut max_v7: Option<chrono::DateTime<chrono::Utc>> = None;
    for raw in ids {
        let Ok(u) = uuid::Uuid::parse_str(raw) else {
            return (win_start, win_end);
        };
        let Some(ts) = u.get_timestamp() else {
            return (win_start, win_end);
        };
        let (secs, nanos) = ts.to_unix();
        let Ok(secs_i64) = i64::try_from(secs) else {
            return (win_start, win_end);
        };
        let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(secs_i64, nanos) else {
            return (win_start, win_end);
        };
        if dt < win_start || dt > win_end {
            return (win_start, win_end);
        }
        min_v7 = Some(min_v7.map_or(dt, |cur| cur.min(dt)));
        max_v7 = Some(max_v7.map_or(dt, |cur| cur.max(dt)));
    }
    if let (Some(min_dt), Some(max_dt)) = (min_v7, max_v7) {
        let tight_start = win_start.max(min_dt - chrono::Duration::seconds(60));
        let tight_end = win_end.min(max_dt + chrono::Duration::seconds(120));
        if tight_start < tight_end {
            return (tight_start, tight_end);
        }
    }
    (win_start, win_end)
}

pub async fn billing(pool: &PgPool, params: &TraceBillingParams) -> axum::response::Response {
    let ids = match parse_request_ids(&params.request_ids) {
        Ok(ids) => ids,
        Err(e) => return ApiResponse::err(StatusCode::BAD_REQUEST, e),
    };
    let tenant_ids = match parse_tenant_ids(params.tenant_ids.as_deref()) {
        Ok(ids) => ids,
        Err(e) => return ApiResponse::err(StatusCode::BAD_REQUEST, e),
    };
    let (win_start, win_end) =
        match resolve_billing_window(params.start, params.end, chrono::Utc::now()) {
            Ok(window) => window,
            Err(e) => return ApiResponse::err(StatusCode::BAD_REQUEST, e),
        };
    let rows = if tenant_ids.is_empty() {
        let (q_start, q_end) = tighten_window_from_uuidv7(&ids, win_start, win_end);
        sqlx::query_as::<_, TraceBillingRow>(build_trace_billing_sql(false))
            .bind(&ids)
            .bind(q_start)
            .bind(q_end)
            .fetch_all(pool)
            .await
    } else {
        sqlx::query_as::<_, TraceBillingRow>(build_trace_billing_sql(true))
            .bind(&ids)
            .bind(win_start)
            .bind(win_end)
            .bind(&tenant_ids)
            .fetch_all(pool)
            .await
    };
    match rows {
        Ok(rows) => ApiResponse::ok(rows).into_response(),
        Err(e) => {
            tracing::warn!("查询 trace 计费流水失败: {e}");
            ApiResponse::err(StatusCode::INTERNAL_SERVER_ERROR, "查询计费流水失败")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_params_skip_empty_and_false() {
        let p = TraceSearchParams {
            request_id: Some("  ".into()),
            service: Some("mazbri-gateway".into()),
            errors_only: Some(false),
            include_internal: Some(false),
            min_duration_ms: Some(1500),
            page: Some(2),
            page_size: Some(20),
            ..TraceSearchParams::default()
        };
        assert_eq!(
            search_params(&p),
            vec![
                ("service", "mazbri-gateway".to_string()),
                ("min_duration_ms", "1500".to_string()),
                ("page", "2".to_string()),
                ("page_size", "20".to_string()),
            ]
        );
        let with_internal = TraceSearchParams {
            include_internal: Some(true),
            ..TraceSearchParams::default()
        };
        assert_eq!(
            search_params(&with_internal),
            vec![("include_internal", "true".to_string())]
        );
    }

    #[test]
    fn request_ids_are_validated() {
        assert!(parse_request_ids("").is_err());
        assert!(parse_request_ids(&"x".repeat(129)).is_err());
        let ok = parse_request_ids("23222057-38d7-48ed-be6c-22e7eefa9add, req-custom-1, ")
            .expect("valid");
        assert_eq!(ok.len(), 2);
        let many = vec!["23222057-38d7-48ed-be6c-22e7eefa9add"; MAX_BILLING_REQUESTS + 1].join(",");
        assert!(parse_request_ids(&many).is_err());
    }

    #[test]
    fn tenant_ids_and_window_are_validated_and_bounded() {
        let tid = Uuid::nil().to_string();
        assert_eq!(parse_tenant_ids(None).expect("none"), Vec::<Uuid>::new());
        assert_eq!(
            parse_tenant_ids(Some(&format!("{tid}, {tid}")))
                .expect("dedup")
                .len(),
            1
        );
        assert!(parse_tenant_ids(Some("not-a-uuid")).is_err());

        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).expect("ts");
        let (s, e) = resolve_billing_window(None, None, now).expect("default 1h");
        assert_eq!(e.timestamp() - s.timestamp(), DEFAULT_BILLING_LOOKBACK_SECS);

        assert!(resolve_billing_window(Some(1000), Some(1000 + 7200), now).is_ok());
        assert!(resolve_billing_window(Some(1000), Some(1000 + 7201), now).is_err());
        assert!(resolve_billing_window(Some(2000), Some(1000), now).is_err());

        let with_tenants = build_trace_billing_sql(true);
        assert!(with_tenants.contains("r.tenant_id = ANY($4)"));
        assert!(with_tenants.contains("INTERVAL '24 hours'"));
        let without_tenants = build_trace_billing_sql(false);
        assert!(!without_tenants.contains("r.tenant_id = ANY($4)"));
        assert!(without_tenants.contains("r.recorded_at >= $2 AND r.recorded_at <= $3"));
    }
}
