//! Trace 页面：analytics trace 接口转发，以及按 `request_id` 关联计费流水（CH `billing_charges` + PG `usage_outbox` / `billing_event_dedup`）。
use crate::analytics_client::{
    AnalyticsBillingChargeFallbackRequest, AnalyticsBillingChargeRecord, AnalyticsHttpClient,
};
use crate::response::ApiResponse;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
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

/// 一条请求的计费流水（CH `billing_charges` / PG `billing_event_dedup` 实扣凭证与 `usage_outbox` 状态）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TraceBillingRow {
    pub request_id: String,
    pub event_id: Uuid,
    pub outbox_status: String,
    pub retry_count: i32,
    pub error_message: Option<String>,
    pub trace_parent: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub processed_at: Option<DateTime<Utc>>,
    pub product_id: Option<String>,
    pub billable_units: Option<i64>,
    pub billable_amount: Option<String>,
    pub charge_status: Option<String>,
    pub charged_at: Option<DateTime<Utc>>,
    pub recorded_at: Option<DateTime<Utc>>,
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

#[derive(Debug, Clone, sqlx::FromRow)]
struct OutboxBillingRow {
    request_id: String,
    event_id: Uuid,
    outbox_status: String,
    retry_count: i32,
    error_message: Option<String>,
    trace_parent: Option<String>,
    created_at: Option<DateTime<Utc>>,
    processed_at: Option<DateTime<Utc>>,
    product_id: Option<String>,
    billable_units: Option<i64>,
    billable_amount: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct DedupBillingRow {
    event_id: Uuid,
    recorded_at: DateTime<Utc>,
    billable_amount: String,
}

const OUTBOX_BY_REQUEST_IDS_SQL: &str = "SELECT \
    o.request_id, o.event_id, o.status::text AS outbox_status, \
    o.retry_count, o.error_message, o.trace_parent, \
    o.created_at, o.processed_at, o.product_id, \
    o.billable_units, o.billable_amount::text AS billable_amount \
 FROM usage_outbox o \
 WHERE o.request_id = ANY($1)";

const OUTBOX_BY_REQUEST_IDS_WITH_TENANTS_SQL: &str = "SELECT \
    o.request_id, o.event_id, o.status::text AS outbox_status, \
    o.retry_count, o.error_message, o.trace_parent, \
    o.created_at, o.processed_at, o.product_id, \
    o.billable_units, o.billable_amount::text AS billable_amount \
 FROM usage_outbox o \
 WHERE o.request_id = ANY($1) AND o.tenant_id = ANY($2)";

const DEDUP_POINT_LOOKUP_SQL: &str = "SELECT \
    event_id, recorded_at, billable_amount::text AS billable_amount \
 FROM billing_event_dedup \
 WHERE recorded_at >= $2 AND recorded_at <= $3 \
   AND event_id = ANY($1)";

const DEDUP_POINT_LOOKUP_WITH_TENANTS_SQL: &str = "SELECT \
    event_id, recorded_at, billable_amount::text AS billable_amount \
 FROM billing_event_dedup \
 WHERE recorded_at >= $2 AND recorded_at <= $3 \
   AND event_id = ANY($1) \
   AND tenant_id = ANY($4)";

fn non_empty_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

type DedupLookupKeys = (Vec<Uuid>, Option<(DateTime<Utc>, DateTime<Utc>)>);

fn build_dedup_trace_row(
    dedup: DedupBillingRow,
    outbox: Option<&OutboxBillingRow>,
    fallback: Option<&AnalyticsBillingChargeFallbackRequest>,
) -> TraceBillingRow {
    let request_id = outbox
        .map(|o| o.request_id.clone())
        .or_else(|| fallback.map(|f| f.request_id.clone()))
        .unwrap_or_default();
    let product_id = outbox
        .and_then(|o| o.product_id.clone())
        .or_else(|| fallback.and_then(|f| non_empty_opt(&f.product_id)));
    let billable_units = outbox.and_then(|o| o.billable_units).or(Some(1));
    TraceBillingRow {
        request_id,
        event_id: dedup.event_id,
        outbox_status: outbox.map_or_else(|| "processed".to_string(), |o| o.outbox_status.clone()),
        retry_count: outbox.map_or(0, |o| o.retry_count),
        error_message: outbox.and_then(|o| o.error_message.clone()),
        trace_parent: outbox.and_then(|o| o.trace_parent.clone()),
        created_at: outbox
            .and_then(|o| o.created_at)
            .or(Some(dedup.recorded_at)),
        processed_at: outbox
            .and_then(|o| o.processed_at)
            .or(Some(dedup.recorded_at)),
        product_id,
        billable_units,
        billable_amount: Some(dedup.billable_amount),
        charge_status: Some("charged".to_string()),
        charged_at: outbox
            .and_then(|o| o.processed_at)
            .or(Some(dedup.recorded_at)),
        recorded_at: Some(dedup.recorded_at),
    }
}

fn merge_trace_billing_rows(
    ch_charges: Vec<AnalyticsBillingChargeRecord>,
    fallback_requests: &[AnalyticsBillingChargeFallbackRequest],
    outbox_rows: Vec<OutboxBillingRow>,
    dedup_rows: Vec<DedupBillingRow>,
) -> Vec<TraceBillingRow> {
    let mut outbox_by_event: HashMap<Uuid, OutboxBillingRow> = outbox_rows
        .into_iter()
        .map(|row| (row.event_id, row))
        .collect();
    let fallback_by_event: HashMap<Uuid, &AnalyticsBillingChargeFallbackRequest> =
        fallback_requests
            .iter()
            .filter_map(|req| {
                Uuid::parse_str(req.event_id.trim())
                    .ok()
                    .map(|id| (id, req))
            })
            .collect();

    let mut rows = Vec::new();
    let mut seen_events: HashSet<Uuid> = HashSet::new();

    for charge in ch_charges {
        let Ok(event_id) = Uuid::parse_str(charge.event_id.trim()) else {
            continue;
        };
        if !seen_events.insert(event_id) {
            continue;
        }
        let outbox = outbox_by_event.remove(&event_id);
        let recorded_at = DateTime::<Utc>::from_timestamp_millis(charge.recorded_at_ms);
        let charged_at = DateTime::<Utc>::from_timestamp_millis(charge.charged_at_ms);
        let request_id = non_empty_opt(&charge.request_id)
            .or_else(|| outbox.as_ref().map(|o| o.request_id.clone()))
            .unwrap_or_default();
        let product_id = non_empty_opt(&charge.product_id)
            .or_else(|| outbox.as_ref().and_then(|o| o.product_id.clone()));
        rows.push(TraceBillingRow {
            request_id,
            event_id,
            outbox_status: outbox
                .as_ref()
                .map_or_else(|| "processed".to_string(), |o| o.outbox_status.clone()),
            retry_count: outbox.as_ref().map_or(0, |o| o.retry_count),
            error_message: outbox.as_ref().and_then(|o| o.error_message.clone()),
            trace_parent: outbox.as_ref().and_then(|o| o.trace_parent.clone()),
            created_at: outbox.as_ref().and_then(|o| o.created_at).or(recorded_at),
            processed_at: outbox
                .as_ref()
                .and_then(|o| o.processed_at)
                .or(charged_at)
                .or(recorded_at),
            product_id,
            billable_units: Some(charge.billable_units),
            billable_amount: Some(charge.billable_amount),
            charge_status: Some("charged".to_string()),
            charged_at,
            recorded_at,
        });
    }

    for dedup in dedup_rows {
        if !seen_events.insert(dedup.event_id) {
            continue;
        }
        let outbox = outbox_by_event.remove(&dedup.event_id);
        let fallback = fallback_by_event.get(&dedup.event_id).copied();
        rows.push(build_dedup_trace_row(dedup, outbox.as_ref(), fallback));
    }

    for outbox in outbox_by_event.into_values() {
        rows.push(TraceBillingRow {
            request_id: outbox.request_id,
            event_id: outbox.event_id,
            outbox_status: outbox.outbox_status,
            retry_count: outbox.retry_count,
            error_message: outbox.error_message,
            trace_parent: outbox.trace_parent,
            created_at: outbox.created_at,
            processed_at: outbox.processed_at,
            product_id: outbox.product_id,
            billable_units: outbox.billable_units,
            billable_amount: outbox.billable_amount,
            charge_status: None,
            charged_at: None,
            recorded_at: None,
        });
    }

    rows.sort_by_key(|r| r.created_at);
    rows
}

fn collect_dedup_lookup_keys(
    ch_charges: &[AnalyticsBillingChargeRecord],
    fallback_requests: &[AnalyticsBillingChargeFallbackRequest],
    outbox_rows: &[OutboxBillingRow],
) -> DedupLookupKeys {
    let ch_events: HashSet<Uuid> = ch_charges
        .iter()
        .filter_map(|c| Uuid::parse_str(c.event_id.trim()).ok())
        .collect();
    let outbox_events: HashSet<Uuid> = outbox_rows.iter().map(|o| o.event_id).collect();

    let mut event_ids = Vec::new();
    let mut seen = HashSet::new();
    let mut min_ts: Option<DateTime<Utc>> = None;
    let mut max_ts: Option<DateTime<Utc>> = None;

    let mut consider = |event_id: Uuid| {
        if ch_events.contains(&event_id) || !seen.insert(event_id) {
            return;
        }
        let Some(recorded_at) = mazbri_billing::deterministic_recorded_at(event_id) else {
            return;
        };
        event_ids.push(event_id);
        min_ts = Some(min_ts.map_or(recorded_at, |cur| cur.min(recorded_at)));
        max_ts = Some(max_ts.map_or(recorded_at, |cur| cur.max(recorded_at)));
    };

    for req in fallback_requests {
        if let Ok(event_id) = Uuid::parse_str(req.event_id.trim())
            && !outbox_events.contains(&event_id)
        {
            consider(event_id);
        }
    }
    for outbox in outbox_rows {
        if outbox.outbox_status == "processed" {
            consider(outbox.event_id);
        }
    }

    let bounds = min_ts.zip(max_ts);
    (event_ids, bounds)
}

pub async fn billing(
    analytics_client: &AnalyticsHttpClient,
    pool: &PgPool,
    params: &TraceBillingParams,
) -> axum::response::Response {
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

    let ch_tenant_filter = if tenant_ids.is_empty() {
        None
    } else {
        Some(tenant_ids.as_slice())
    };
    let ch_resp = match analytics_client
        .billing_charges_by_request_ids(
            &ids,
            win_start.timestamp(),
            win_end.timestamp(),
            ch_tenant_filter,
        )
        .await
    {
        Ok(resp) => resp,
        Err(e) => return e.into_response("trace 计费流水查询"),
    };

    let outbox_rows = if tenant_ids.is_empty() {
        sqlx::query_as::<_, OutboxBillingRow>(OUTBOX_BY_REQUEST_IDS_SQL)
            .bind(&ids)
            .fetch_all(pool)
            .await
    } else {
        sqlx::query_as::<_, OutboxBillingRow>(OUTBOX_BY_REQUEST_IDS_WITH_TENANTS_SQL)
            .bind(&ids)
            .bind(&tenant_ids)
            .fetch_all(pool)
            .await
    };
    let outbox_rows = match outbox_rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("查询 trace usage_outbox 失败: {e}");
            return ApiResponse::err(StatusCode::INTERNAL_SERVER_ERROR, "查询计费流水失败");
        }
    };

    let (dedup_ids, dedup_bounds) =
        collect_dedup_lookup_keys(&ch_resp.charges, &ch_resp.fallback_requests, &outbox_rows);
    let dedup_rows = if let Some((min_ts, max_ts)) = dedup_bounds {
        let query_res = if tenant_ids.is_empty() {
            sqlx::query_as::<_, DedupBillingRow>(DEDUP_POINT_LOOKUP_SQL)
                .bind(&dedup_ids)
                .bind(min_ts)
                .bind(max_ts)
                .fetch_all(pool)
                .await
        } else {
            sqlx::query_as::<_, DedupBillingRow>(DEDUP_POINT_LOOKUP_WITH_TENANTS_SQL)
                .bind(&dedup_ids)
                .bind(min_ts)
                .bind(max_ts)
                .bind(&tenant_ids)
                .fetch_all(pool)
                .await
        };
        match query_res {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("查询 trace billing_event_dedup 失败: {e}");
                return ApiResponse::err(StatusCode::INTERNAL_SERVER_ERROR, "查询计费流水失败");
            }
        }
    } else {
        Vec::new()
    };

    let rows = merge_trace_billing_rows(
        ch_resp.charges,
        &ch_resp.fallback_requests,
        outbox_rows,
        dedup_rows,
    );
    ApiResponse::ok(rows).into_response()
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
        assert!(DEDUP_POINT_LOOKUP_SQL.contains("FROM billing_event_dedup"));
        assert!(DEDUP_POINT_LOOKUP_WITH_TENANTS_SQL.contains("tenant_id = ANY($4)"));
    }

    #[test]
    fn merge_trace_billing_covers_ch_dedup_gap_and_outbox_only() {
        let ch_event = Uuid::now_v7();
        let dedup_event = Uuid::now_v7();
        let outbox_only_event = Uuid::now_v7();
        let t1 = DateTime::<Utc>::from_timestamp(1_765_891_200, 0).expect("t1");
        let t2 = DateTime::<Utc>::from_timestamp(1_765_891_205, 0).expect("t2");
        let t3 = DateTime::<Utc>::from_timestamp(1_765_891_210, 0).expect("t3");

        let ch_charges = vec![AnalyticsBillingChargeRecord {
            event_id: ch_event.to_string(),
            request_id: "req-ch".to_string(),
            tenant_id: Uuid::nil().to_string(),
            product_id: "prod-a".to_string(),
            billable_units: 1,
            billable_amount: "0.020000".to_string(),
            recorded_at_ms: t1.timestamp_millis(),
            charged_at_ms: t1.timestamp_millis() + 50,
        }];
        let fallback_requests = vec![AnalyticsBillingChargeFallbackRequest {
            request_id: "req-dedup".to_string(),
            event_id: dedup_event.to_string(),
            tenant_id: Uuid::nil().to_string(),
            product_id: "prod-b".to_string(),
            price: "0.030000".to_string(),
            billable: 1,
        }];
        let outbox_rows = vec![OutboxBillingRow {
            request_id: "req-outbox".to_string(),
            event_id: outbox_only_event,
            outbox_status: "failed".to_string(),
            retry_count: 2,
            error_message: Some("insufficient balance".to_string()),
            trace_parent: None,
            created_at: Some(t3),
            processed_at: None,
            product_id: Some("prod-c".to_string()),
            billable_units: Some(1),
            billable_amount: Some("0.040000".to_string()),
        }];

        let (lookup_ids, bounds) =
            collect_dedup_lookup_keys(&ch_charges, &fallback_requests, &outbox_rows);
        assert_eq!(lookup_ids, vec![dedup_event]);
        assert!(bounds.is_some());

        let dedup_rows = vec![DedupBillingRow {
            event_id: dedup_event,
            recorded_at: t2,
            billable_amount: "0.030000".to_string(),
        }];
        let merged =
            merge_trace_billing_rows(ch_charges, &fallback_requests, outbox_rows, dedup_rows);
        assert_eq!(merged.len(), 3);

        assert_eq!(merged[0].request_id, "req-ch");
        assert_eq!(merged[0].charge_status.as_deref(), Some("charged"));
        assert_eq!(merged[0].outbox_status, "processed");

        assert_eq!(merged[1].request_id, "req-dedup");
        assert_eq!(merged[1].charge_status.as_deref(), Some("charged"));
        assert_eq!(merged[1].product_id.as_deref(), Some("prod-b"));
        assert_eq!(merged[1].billable_amount.as_deref(), Some("0.030000"));

        assert_eq!(merged[2].request_id, "req-outbox");
        assert_eq!(merged[2].charge_status, None);
        assert_eq!(merged[2].outbox_status, "failed");

        let json = serde_json::to_value(&merged[0]).expect("json");
        assert!(json.get("usage_record_id").is_none());
    }
}
