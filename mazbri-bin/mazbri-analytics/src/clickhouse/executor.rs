use super::client::ClickHouseClient;
use super::queries::{
    build_aggregation_by_route_sql, build_aggregation_by_status_sql, build_aggregation_by_time_sql,
    build_aggregation_conditions, build_aggregation_summary_sql, build_request_log_conditions,
    build_request_logs_agg_count_sql, build_request_logs_by_keys_sql, build_request_logs_count_sql,
    build_request_logs_data_sql, build_request_logs_keys_sql, build_where_clause,
    get_time_bucket_expression,
};
use super::types::{
    CallHistogramRow, GroupedCountRow, RequestLogKeyRow, RequestLogRow, StageLogEntry, SummaryRow,
    TimeBucketRow, TraceStageSpanRow, datetime64_ns_to_utc,
};
use crate::error::Result;
use crate::greptimedb::{
    RequestLogAggregation, RequestLogAggregationParams, RequestLogEntry, RequestLogQueryParams,
    RequestLogQueryResult,
};
use mazbri_core::list_query::BoundCond;
use std::collections::{HashMap, HashSet};

const MAX_RAW_FALLBACK_QUERIES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawRequestAggregationPlan {
    include_path_breakdown: bool,
    include_status_breakdown: bool,
    include_time_breakdown: bool,
}

impl RawRequestAggregationPlan {
    fn from_params(params: &RequestLogAggregationParams) -> Self {
        Self {
            include_path_breakdown: params.group_by_route,
            include_status_breakdown: true,
            include_time_breakdown: params.group_by_time.is_some(),
        }
    }

    fn query_budget(self) -> usize {
        1 + usize::from(self.include_path_breakdown)
            + usize::from(self.include_status_breakdown)
            + usize::from(self.include_time_breakdown)
    }
}

impl ClickHouseClient {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn query_request_logs(
        &self,
        params: &RequestLogQueryParams,
    ) -> Result<RequestLogQueryResult> {
        self.with_query_timeout("request_logs", self.query_request_logs_inner(params))
            .await
    }

    async fn query_request_logs_inner(
        &self,
        params: &RequestLogQueryParams,
    ) -> Result<RequestLogQueryResult> {
        if let Some(universe_limit) = params.latest_universe_limit {
            // Latest-N: event-target scope → top N by time → then apply search/filters (without time bounds).
            let scope_conds =
                crate::clickhouse::queries::build_request_log_scope_conditions(params);
            let filter_conds =
                crate::clickhouse::queries::build_request_log_filter_conditions(params, false)?;
            let universe_where = build_where_clause(&scope_conds);
            let outer_where = build_where_clause(&filter_conds);
            let count_sql =
                crate::clickhouse::queries::build_request_logs_latest_universe_count_sql(
                    &universe_where,
                    &outer_where,
                    universe_limit,
                )?;
            let data_sql = crate::clickhouse::queries::build_request_logs_latest_universe_data_sql(
                &universe_where,
                &outer_where,
                universe_limit,
                params.limit,
                params.offset,
            )?;
            let (total, rows) = tokio::try_join!(
                self.execute_count_query_inner(&count_sql),
                self.execute_bound_query::<RequestLogRow>(&data_sql.sql, &data_sql.binds),
            )?;
            let logs = dedup_request_log_rows(rows, params.limit);
            tracing::debug!("Queried {} request logs (total: {})", logs.len(), total);
            return Ok(RequestLogQueryResult { logs, total });
        }

        let conditions = build_request_log_conditions(params)?;
        let where_clause = build_where_clause(&conditions);
        let count_sql = match build_request_logs_agg_count_sql(params)? {
            Some(agg) => agg,
            None => build_request_logs_count_sql(&where_clause),
        };
        let key_fetch_limit = params.limit.saturating_add(16).min(20_000);
        let keys_sql = build_request_logs_keys_sql(&where_clause, key_fetch_limit, params.offset)?;

        // Phase 1: 并行查总数与轻量 4 列分页键（避免全表 FINAL + 48 列排序 30s 超时）。
        let (total, raw_keys) = tokio::try_join!(
            self.execute_count_query_inner(&count_sql),
            self.execute_bound_query::<RequestLogKeyRow>(&keys_sql.sql, &keys_sql.binds),
        )?;

        let mut seen_keys = HashSet::with_capacity(params.limit);
        let mut keys: Vec<RequestLogKeyRow> = Vec::with_capacity(params.limit);
        for key in raw_keys {
            let identity = (
                key.timestamp,
                key.request_id.clone(),
                key.event_target.clone(),
                key.attempt_order,
            );
            if seen_keys.insert(identity) {
                keys.push(key);
                if keys.len() >= params.limit {
                    break;
                }
            }
        }
        if keys.is_empty() {
            return Ok(RequestLogQueryResult {
                logs: Vec::new(),
                total,
            });
        }

        // Phase 2: 按命中的 request_id + 紧缩时间窗回表拉全 48 列（命中 idx_request_id + idx_ts）。
        let logs = if keys.iter().all(|k| !k.request_id.is_empty()) {
            self.hydrate_request_logs_by_keys(params.event_target, keys)
                .await?
        } else {
            let data_sql = build_request_logs_data_sql(&where_clause, params.limit, params.offset)?;
            let rows = self
                .execute_bound_query::<RequestLogRow>(&data_sql.sql, &data_sql.binds)
                .await?;
            dedup_request_log_rows(rows, params.limit)
        };
        tracing::debug!("Queried {} request logs (total: {})", logs.len(), total);
        Ok(RequestLogQueryResult { logs, total })
    }

    async fn hydrate_request_logs_by_keys(
        &self,
        event_target: Option<crate::greptimedb::EventTarget>,
        keys: Vec<RequestLogKeyRow>,
    ) -> Result<Vec<RequestLogEntry>> {
        let min_ts_ns = keys.iter().map(|k| k.timestamp).min().unwrap_or(0);
        let max_ts_ns = keys.iter().map(|k| k.timestamp).max().unwrap_or(min_ts_ns);
        let min_ts = datetime64_ns_to_utc(min_ts_ns);
        let max_ts = datetime64_ns_to_utc(max_ts_ns);
        let mut unique_ids = Vec::with_capacity(keys.len());
        let mut id_seen = HashSet::with_capacity(keys.len());
        for key in &keys {
            if id_seen.insert(key.request_id.as_str()) {
                unique_ids.push(key.request_id.clone());
            }
        }
        let by_keys_sql =
            build_request_logs_by_keys_sql(&min_ts, &max_ts, event_target, &unique_ids)?;
        let hydrated = self
            .execute_bound_query::<RequestLogRow>(&by_keys_sql.sql, &by_keys_sql.binds)
            .await?;
        let mut by_identity: HashMap<(i64, String, String, u32), RequestLogRow> =
            HashMap::with_capacity(hydrated.len());
        for row in hydrated {
            let id = (
                row.timestamp,
                row.request_id.clone(),
                row.event_target.clone(),
                row.attempt_order,
            );
            by_identity.entry(id).or_insert(row);
        }
        let mut ordered = Vec::with_capacity(keys.len());
        for key in keys {
            let id = (
                key.timestamp,
                key.request_id,
                key.event_target,
                key.attempt_order,
            );
            if let Some(row) = by_identity.remove(&id) {
                ordered.push(RequestLogEntry::from(row));
            }
        }
        Ok(ordered)
    }

    /// 调用量与错误随时间分布（过滤条件与 [`Self::query_request_logs`] 区间模式一致）。
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn histogram_request_logs(
        &self,
        params: &RequestLogQueryParams,
        bucket_seconds: u32,
    ) -> Result<Vec<CallHistogramRow>> {
        let conditions = build_request_log_conditions(params)?;
        let bound = crate::clickhouse::queries::build_request_logs_histogram_sql(
            &build_where_clause(&conditions),
            bucket_seconds,
        );
        self.with_query_timeout(
            "request_logs_histogram",
            self.execute_bound_query(&bound.sql, &bound.binds),
        )
        .await
    }

    /// 根据关联 `calls` 从 `otel_traces` 查询阶段 Span 并合成 `platform_summary`；
    /// 超出保留期或 `otel_traces` 查询异常时自动回退至访问日志耗时分项，不中断响应。
    pub async fn request_stages(
        &self,
        calls: &[RequestLogEntry],
        filter_request_id: Option<&str>,
    ) -> Vec<StageLogEntry> {
        if calls.is_empty() {
            return Vec::new();
        }
        let mut trace_ids: Vec<String> = calls
            .iter()
            .filter_map(|c| crate::clickhouse::traces::validate_trace_id(&c.trace_id).ok())
            .collect();
        trace_ids.sort_unstable();
        trace_ids.dedup();
        let spans = self.fetch_trace_stage_spans(&trace_ids).await;
        assemble_stage_entries(calls, &spans, filter_request_id)
    }

    async fn fetch_trace_stage_spans(
        &self,
        trace_ids: &[String],
    ) -> Vec<crate::clickhouse::types::TraceStageSpanRow> {
        use crate::clickhouse::types::{TraceStageBoundsRow, TraceStageSpanRow};
        if trace_ids.is_empty() {
            return Vec::new();
        }
        let Ok(bounds_q) = crate::clickhouse::queries::build_trace_stage_bounds_sql(trace_ids)
        else {
            return Vec::new();
        };
        let bounds = match self
            .with_query_timeout(
                "request_stages_bounds",
                self.execute_bound_query::<TraceStageBoundsRow>(&bounds_q.sql, &bounds_q.binds),
            )
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "request_stages: trace bounds lookup failed; using call fallback");
                return Vec::new();
            }
        };
        let Some(win) = bounds.first().filter(|r| r.cnt > 0) else {
            return Vec::new();
        };
        let min_s = win.min_s.saturating_sub(5);
        let max_s = win.max_s.saturating_add(5);
        let Ok(spans_q) =
            crate::clickhouse::queries::build_request_stages_sql(trace_ids, min_s, max_s)
        else {
            return Vec::new();
        };
        match self
            .with_query_timeout(
                "request_stages",
                self.execute_bound_query::<TraceStageSpanRow>(&spans_q.sql, &spans_q.binds),
            )
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "request_stages: otel_traces query failed; using call fallback");
                Vec::new()
            }
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn aggregate_request_logs(
        &self,
        params: &RequestLogAggregationParams,
    ) -> Result<RequestLogAggregation> {
        self.with_query_timeout(
            "request_log_aggregation",
            self.aggregate_request_logs_inner(params),
        )
        .await
    }

    async fn aggregate_request_logs_inner(
        &self,
        params: &RequestLogAggregationParams,
    ) -> Result<RequestLogAggregation> {
        self.aggregate_request_logs_from_raw(params).await
    }

    async fn aggregate_request_logs_from_raw(
        &self,
        params: &RequestLogAggregationParams,
    ) -> Result<RequestLogAggregation> {
        let conditions = build_aggregation_conditions(params)?;
        let where_clause = build_where_clause(&conditions);
        let raw_query_plan = RawRequestAggregationPlan::from_params(params);
        debug_assert!(raw_query_plan.query_budget() <= MAX_RAW_FALLBACK_QUERIES);
        tracing::info!(
            query_budget = raw_query_plan.query_budget(),
            include_path_breakdown = raw_query_plan.include_path_breakdown,
            include_status_breakdown = raw_query_plan.include_status_breakdown,
            include_time_breakdown = raw_query_plan.include_time_breakdown,
            "Executing request aggregation on request_logs FINAL"
        );
        let summary_sql = build_aggregation_summary_sql(&where_clause);
        let summary_results = self
            .execute_bound_query::<SummaryRow>(&summary_sql.sql, &summary_sql.binds)
            .await?;
        let summary = summary_results.into_iter().next().unwrap_or_default();

        if summary.total == 0 {
            tracing::info!(
                "Raw request aggregation summary returned zero rows; skipping breakdown queries"
            );
            return Ok(assemble_aggregation(
                params,
                &SummaryRow::default(),
                (HashMap::new(), HashMap::new(), Vec::new()),
            ));
        }

        let by_route = if raw_query_plan.include_path_breakdown {
            let route_sql = build_aggregation_by_route_sql(&where_clause);
            self.query_grouped_counts(&route_sql).await?
        } else {
            HashMap::new()
        };

        let by_status_raw: HashMap<String, u64> = if raw_query_plan.include_status_breakdown {
            let status_sql = build_aggregation_by_status_sql(&where_clause);
            self.query_grouped_counts(&status_sql).await?
        } else {
            HashMap::new()
        };

        let by_status = parse_status_counts(by_status_raw, "");

        let by_time = if raw_query_plan.include_time_breakdown {
            let group_by = params
                .group_by_time
                .as_deref()
                .expect("time breakdown requires group_by_time");
            let time_expr = get_time_bucket_expression(group_by);
            let time_sql = build_aggregation_by_time_sql(&time_expr, &where_clause);
            let time_rows = self
                .execute_bound_query::<TimeBucketRow>(&time_sql.sql, &time_sql.binds)
                .await?;
            time_rows
                .into_iter()
                .map(TimeBucketRow::into_time_bucket)
                .collect()
        } else {
            Vec::new()
        };

        tracing::debug!(
            "Aggregated request logs: total={}, avg_duration={:.2}us, avg_upstream_service_time={:.2}us, avg_dependency_wait={:.2}us, routes={}, statuses={}, time_buckets={}",
            summary.total,
            summary.avg_duration_us,
            summary.avg_upstream_service_time_us,
            summary.avg_dependency_wait_us,
            by_route.len(),
            by_status.len(),
            by_time.len()
        );

        Ok(assemble_aggregation(
            params,
            &summary,
            (by_route, by_status, by_time),
        ))
    }

    async fn query_grouped_counts(&self, bound: &BoundCond) -> Result<HashMap<String, u64>> {
        let results = self
            .execute_bound_query::<GroupedCountRow>(&bound.sql, &bound.binds)
            .await?;
        let mut result = HashMap::new();
        for row in results {
            result.insert(row.key, row.cnt);
        }
        Ok(result)
    }
}

fn dedup_request_log_rows(rows: Vec<RequestLogRow>, limit: usize) -> Vec<RequestLogEntry> {
    let mut seen = HashSet::with_capacity(rows.len().min(limit));
    let mut logs = Vec::with_capacity(rows.len().min(limit));
    for row in rows {
        let id = (
            row.timestamp,
            row.request_id.clone(),
            row.event_target.clone(),
            row.attempt_order,
        );
        if seen.insert(id) {
            logs.push(RequestLogEntry::from(row));
            if logs.len() >= limit {
                break;
            }
        }
    }
    logs
}

fn assemble_aggregation(
    params: &RequestLogAggregationParams,
    summary: &SummaryRow,
    (by_route, by_status, by_time): (
        HashMap<String, u64>,
        HashMap<u16, u64>,
        Vec<crate::greptimedb::TimeBucket>,
    ),
) -> RequestLogAggregation {
    RequestLogAggregation {
        period_start: params.start_time,
        period_end: params.end_time,
        total_requests: summary.total,
        avg_duration_us: summary.avg_duration_us,
        avg_upstream_service_time_us: summary.avg_upstream_service_time_us,
        avg_dependency_wait_us: summary.avg_dependency_wait_us,
        avg_internal_us: summary.avg_internal_us,
        avg_post_response_us: summary.avg_post_response_us,
        by_route,
        by_status,
        by_time,
    }
}

/// 解析状态码分组；非法键最多告警 2 条后汇总。
fn parse_status_counts(raw: HashMap<String, u64>, source: &str) -> HashMap<u16, u64> {
    let mut by_status = HashMap::new();
    let mut invalid_count = 0;
    for (k, v) in raw {
        if let Ok(code) = k.parse::<u16>() {
            by_status.insert(code, v);
        } else {
            invalid_count += 1;
            if invalid_count <= 2 {
                tracing::warn!(key = % k, "Failed to parse status code as u16{source}, skipping");
            }
        }
    }
    if invalid_count > 2 {
        tracing::warn!(
            "... and {} more invalid status codes{source}",
            invalid_count - 2
        );
    }
    by_status
}

fn span_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn assemble_stage_entries(
    calls: &[RequestLogEntry],
    spans: &[TraceStageSpanRow],
    filter_request_id: Option<&str>,
) -> Vec<StageLogEntry> {
    let mut out = Vec::new();
    let gw_calls: Vec<&RequestLogEntry> = calls
        .iter()
        .filter(|c| c.event_target == "gateway")
        .collect();
    for gw in &gw_calls {
        out.push(summary_stage_from_call(gw));
    }
    let matched_spans: Vec<&TraceStageSpanRow> = spans
        .iter()
        .filter(|s| {
            filter_request_id.is_none_or(|req_id| {
                span_attr(&s.span_attributes, "request_id").is_none_or(|sr| sr == req_id)
            })
        })
        .collect();
    for span in &matched_spans {
        out.push(stage_entry_from_span(span, calls));
    }
    for gw in &gw_calls {
        let has_span = !gw.trace_id.is_empty()
            && matched_spans
                .iter()
                .any(|s| s.trace_id.eq_ignore_ascii_case(&gw.trace_id));
        if !has_span {
            append_fallback_sub_stages(&mut out, gw);
        }
    }
    out
}

fn summary_stage_from_call(gw: &RequestLogEntry) -> StageLogEntry {
    let ok = mazbri_core::call_semantics::is_success_row(gw.status_code, &gw.error_code, "");
    StageLogEntry {
        timestamp: gw.timestamp,
        service: gw.service.clone(),
        target: "gateway".to_string(),
        request_id: gw.request_id.clone(),
        attempt_order: gw.attempt_order,
        stage_name: "platform_summary".to_string(),
        stage_us: gw.duration_us,
        status_code: gw.status_code,
        error_code: gw.error_code.clone(),
        error_stage: gw.error_stage.clone(),
        upstream_mode: String::new(),
        result: if ok { "ok" } else { "error" }.to_string(),
    }
}

fn stage_entry_from_span(span: &TraceStageSpanRow, calls: &[RequestLogEntry]) -> StageLogEntry {
    let target = if span.service_name == "mazbri-bypass" {
        "bypass"
    } else {
        "gateway"
    };
    let channel_id = span_attr(&span.span_attributes, "channel_id").unwrap_or("");
    let matched_call = calls
        .iter()
        .find(|c| {
            c.event_target == target
                && c.trace_id.eq_ignore_ascii_case(&span.trace_id)
                && (channel_id.is_empty() || c.channel_id == channel_id)
        })
        .or_else(|| {
            calls
                .iter()
                .find(|c| c.trace_id.eq_ignore_ascii_case(&span.trace_id))
        });
    let request_id = span_attr(&span.span_attributes, "request_id")
        .or_else(|| matched_call.map(|c| c.request_id.as_str()))
        .unwrap_or_default()
        .to_string();
    let attempt_order = span_attr(&span.span_attributes, "attempt_order")
        .and_then(|v| v.parse::<u32>().ok())
        .or_else(|| matched_call.map(|c| c.attempt_order))
        .unwrap_or(0);
    let is_err = span.status_code == "STATUS_CODE_ERROR";
    let status_code = span_attr(&span.span_attributes, "http.status_code")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or_else(|| {
            if is_err {
                matched_call
                    .map(|c| c.status_code)
                    .filter(|&code| code >= 400)
                    .unwrap_or(500)
            } else {
                200
            }
        });
    let error_code = span_attr(&span.span_attributes, "error_code").map_or_else(
        || {
            if is_err {
                matched_call
                    .map(|c| c.error_code.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| span.status_message.clone())
            } else {
                String::new()
            }
        },
        str::to_string,
    );
    let error_stage = span_attr(&span.span_attributes, "error_stage").map_or_else(
        || {
            if is_err {
                span.span_name.clone()
            } else {
                String::new()
            }
        },
        str::to_string,
    );
    let upstream_mode = span_attr(&span.span_attributes, "upstream_mode")
        .or_else(|| span_attr(&span.span_attributes, "adapter"))
        .or_else(|| span_attr(&span.span_attributes, "mode"))
        .unwrap_or_default()
        .to_string();
    let stage_us = u64::try_from(span.duration_ns.max(0) / 1_000).unwrap_or(0);
    StageLogEntry {
        timestamp: datetime64_ns_to_utc(span.start_ns),
        service: span.service_name.clone(),
        target: target.to_string(),
        request_id,
        attempt_order,
        stage_name: span.span_name.clone(),
        stage_us,
        status_code,
        error_code,
        error_stage,
        upstream_mode,
        result: if is_err || status_code >= 400 {
            "error"
        } else {
            "ok"
        }
        .to_string(),
    }
}

fn append_fallback_sub_stages(out: &mut Vec<StageLogEntry>, gw: &RequestLogEntry) {
    let pairs = [
        ("platform_local", gw.internal_us),
        ("dependency_wait", gw.dependency_wait_us),
        ("upstream", gw.upstream_service_time_us),
        ("post_response", gw.post_response_us),
    ];
    for (name, us) in pairs {
        if us == 0 {
            continue;
        }
        let failed = !gw.error_stage.is_empty() && gw.error_stage == name;
        out.push(StageLogEntry {
            timestamp: gw.timestamp,
            service: gw.service.clone(),
            target: "gateway".to_string(),
            request_id: gw.request_id.clone(),
            attempt_order: gw.attempt_order,
            stage_name: name.to_string(),
            stage_us: us,
            status_code: if failed { gw.status_code } else { 200 },
            error_code: if failed {
                gw.error_code.clone()
            } else {
                String::new()
            },
            error_stage: if failed {
                gw.error_stage.clone()
            } else {
                String::new()
            },
            upstream_mode: String::new(),
            result: if failed { "error" } else { "ok" }.to_string(),
        });
    }
}

#[cfg(test)]
mod stage_assembly_tests {
    use super::*;
    use chrono::Utc;

    fn sample_gateway_call(trace_id: &str) -> RequestLogEntry {
        RequestLogEntry {
            timestamp: Utc::now(),
            service: "mazbri-gateway".to_string(),
            host: "h1".to_string(),
            instance_id: "i1".to_string(),
            event_target: "gateway".to_string(),
            message: "ok".to_string(),
            request_id: "req-1".to_string(),
            trace_id: trace_id.to_string(),
            span_id: "s1".to_string(),
            parent_span_id: String::new(),
            tenant_id: "t1".to_string(),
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
            duration_us: 12_000,
            upstream_host: "up".to_string(),
            upstream_status_code: 200,
            upstream_service_time_us: 9_000,
            dependency_wait_us: 1_000,
            internal_us: 3_000,
            post_response_us: 400,
            request_bytes: 64,
            response_bytes: 128,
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
        }
    }

    #[test]
    fn maps_otel_spans_and_emits_platform_summary() {
        let tid = "0123456789abcdef0123456789abcdef";
        let calls = vec![sample_gateway_call(tid)];
        let spans = vec![TraceStageSpanRow {
            trace_id: tid.to_string(),
            service_name: "mazbri-bypass".to_string(),
            span_name: "upstream_wire".to_string(),
            status_code: "STATUS_CODE_OK".to_string(),
            status_message: String::new(),
            start_ns: 1_700_000_000_000_000_000,
            duration_ns: 8_500_000,
            span_attributes: vec![
                ("request_id".to_string(), "req-1".to_string()),
                ("adapter".to_string(), "http_json".to_string()),
                ("http.status_code".to_string(), "200".to_string()),
            ],
        }];
        let out = assemble_stage_entries(&calls, &spans, Some("req-1"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].stage_name, "platform_summary");
        assert_eq!(out[0].stage_us, 12_000);
        assert_eq!(out[1].target, "bypass");
        assert_eq!(out[1].stage_name, "upstream_wire");
        assert_eq!(out[1].stage_us, 8_500);
        assert_eq!(out[1].upstream_mode, "http_json");
    }

    #[test]
    fn synthesizes_fallback_stages_when_spans_expired() {
        let calls = vec![sample_gateway_call("0123456789abcdef0123456789abcdef")];
        let out = assemble_stage_entries(&calls, &[], None);
        let names: Vec<&str> = out.iter().map(|s| s.stage_name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "platform_summary",
                "platform_local",
                "dependency_wait",
                "upstream",
                "post_response"
            ]
        );
    }
}
