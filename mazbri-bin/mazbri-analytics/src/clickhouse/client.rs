use super::types::TotalRow;
use crate::config::ClickHouseConfig;
use crate::error::{AnalyticsError, Result};
use chrono::{DateTime, Utc};
use clickhouse::Client;
use mazbri_core::list_query::{BoundCond, BoundValue};
use std::sync::Arc;
use std::time::Duration;

pub(super) struct ClickHouseCaches {
    pub(super) active_products: moka::future::Cache<(i64, i64), Arc<Vec<String>>>,
    pub(super) product_rank: moka::future::Cache<String, Arc<Vec<super::olap::ProductRankRow>>>,
    pub(super) trace_services:
        moka::future::Cache<(i64, i64), Arc<Vec<super::traces::TraceServiceCount>>>,
    pub(super) trace_deps: moka::future::Cache<(i64, i64), Arc<super::traces::DependencyGraph>>,
}

impl ClickHouseCaches {
    fn new() -> Self {
        Self {
            active_products: moka::future::Cache::builder()
                .max_capacity(256)
                .time_to_live(Duration::from_secs(15))
                .build(),
            product_rank: moka::future::Cache::builder()
                .max_capacity(256)
                .time_to_live(Duration::from_secs(15))
                .build(),
            trace_services: moka::future::Cache::builder()
                .max_capacity(64)
                .time_to_live(Duration::from_secs(45))
                .build(),
            trace_deps: moka::future::Cache::builder()
                .max_capacity(64)
                .time_to_live(Duration::from_secs(45))
                .build(),
        }
    }
}

#[derive(Clone)]
pub struct ClickHouseClient {
    pub(super) inner: Client,
    pub query_timeout_secs: u64,
    pub request_logs_ttl_days: u32,
    pub billing_charges_ttl_days: u32,
    pub(super) caches: Arc<ClickHouseCaches>,
}

impl std::fmt::Debug for ClickHouseClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseClient")
            .field("query_timeout_secs", &self.query_timeout_secs)
            .field("request_logs_ttl_days", &self.request_logs_ttl_days)
            .field("billing_charges_ttl_days", &self.billing_charges_ttl_days)
            .finish_non_exhaustive()
    }
}

pub(crate) fn bind_query(
    mut query: clickhouse::query::Query,
    binds: &[BoundValue],
) -> clickhouse::query::Query {
    for val in binds {
        query = match val {
            BoundValue::Str(s) => query.bind(s.as_str()),
            BoundValue::U64(n) => query.bind(*n),
            BoundValue::I64(n) => query.bind(*n),
            BoundValue::U16(n) => query.bind(*n),
            BoundValue::F64(n) => query.bind(*n),
        };
    }
    query
}

impl ClickHouseClient {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn new(config: &ClickHouseConfig) -> Result<Self> {
        let timeout_secs = config.timeout_secs.max(1);
        let mut client = Client::default()
            .with_url(config.http_url.trim_end_matches('/'))
            .with_database(&config.database)
            .with_option("max_execution_time", timeout_secs.to_string());

        if let Some(ref user) = config.user {
            client = client.with_user(user);
        }
        if let Some(ref password) = config.password {
            client = client.with_password(password);
        }

        Ok(Self {
            inner: client,
            query_timeout_secs: timeout_secs,
            request_logs_ttl_days: config.request_logs_ttl_days.max(1),
            billing_charges_ttl_days: config.billing_charges_ttl_days.max(1),
            caches: Arc::new(ClickHouseCaches::new()),
        })
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn execute_query<T>(&self, sql: &str) -> Result<Vec<T>>
    where
        T: clickhouse::Row + for<'de> serde::Deserialize<'de>,
    {
        self.execute_bound_query(sql, &[]).await
    }

    /// 执行带原生 `.bind(...)` 参数绑定的查询，统一挂载超时、指标与追踪 Span。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询或超时失败时返回错误。
    pub async fn execute_bound_query<T>(&self, sql: &str, binds: &[BoundValue]) -> Result<Vec<T>>
    where
        T: clickhouse::Row + for<'de> serde::Deserialize<'de>,
    {
        let started = std::time::Instant::now();
        let query = bind_query(self.inner.query(sql), binds);
        let result = self
            .with_query_timeout("clickhouse_query", async {
                query
                    .fetch_all::<T>()
                    .await
                    .map_err(|e| AnalyticsError::ClickHouse(format!("ClickHouse error: {e}")))
            })
            .await;
        mazbri_core::metrics::observe_dep("ch", "query", started, result.is_ok());
        record_query_span(
            "clickhouse.query",
            "clickhouse",
            sql,
            started,
            result.as_ref().err(),
        );
        result
    }

    pub(super) async fn execute_count_query_inner(&self, bound: &BoundCond) -> Result<u64> {
        let rows = self
            .execute_bound_query::<TotalRow>(&bound.sql, &bound.binds)
            .await?;
        Ok(rows.first().map_or(0, |r| r.total))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn test_connection(&self) -> Result<()> {
        // ClickHouse types literal `1` as UInt8; RowBinary requires exact width match for u64.
        let rows = self
            .execute_query::<TotalRow>("SELECT toUInt64(1) AS total")
            .await?;
        if rows.is_empty() {
            Err(AnalyticsError::ClickHouse(
                "ClickHouse connection test failed: no results returned".to_string(),
            ))
        } else {
            tracing::info!("ClickHouse connection test successful");
            Ok(())
        }
    }

    /// 使用 `RowBinary` 单次批量写入多行到目标表。
    ///
    /// # Errors
    ///
    /// 序列化、`ClickHouse` 写入或超时失败时返回错误。
    pub async fn insert_rows<T>(&self, table: &str, rows: &[T]) -> Result<()>
    where
        T: clickhouse::Row + serde::Serialize + Send + Sync,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let timeout = Duration::from_secs(self.query_timeout_secs);
        let started = std::time::Instant::now();
        let span_sql = format!("INSERT INTO {table}");
        let result = self
            .with_query_timeout("clickhouse_insert", async {
                let mut insert = self
                    .inner
                    .insert::<T>(table)
                    .map_err(|e| {
                        AnalyticsError::ClickHouse(format!("ClickHouse insert init error: {e}"))
                    })?
                    .with_timeouts(Some(timeout), Some(timeout));
                for row in rows {
                    insert.write(row).await.map_err(|e| {
                        AnalyticsError::ClickHouse(format!("ClickHouse insert write error: {e}"))
                    })?;
                }
                insert.end().await.map_err(|e| {
                    AnalyticsError::ClickHouse(format!("ClickHouse insert end error: {e}"))
                })
            })
            .await;
        mazbri_core::metrics::observe_dep("ch", "insert", started, result.is_ok());
        record_query_span(
            "clickhouse.insert",
            "clickhouse",
            &span_sql,
            started,
            result.as_ref().err(),
        );
        result
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn with_query_timeout<T>(
        &self,
        operation_name: &str,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        match tokio::time::timeout(Duration::from_secs(self.query_timeout_secs), future).await {
            Ok(result) => result,
            Err(_) => Err(AnalyticsError::QueryTimeout(format!(
                "{} query timed out after {} seconds",
                operation_name, self.query_timeout_secs
            ))),
        }
    }

    /// 按左闭右开 UTC 时间窗 `[start, end)` 与原生参数绑定查询上游旁路汇总。
    ///
    /// # Errors
    ///
    /// 时间格式非法、范围反转或 `ClickHouse` 查询失败时返回错误。
    pub async fn fetch_upstream_usage_summary_window(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        supplier_code: Option<&str>,
        channel_code: Option<&str>,
        supplier_id: Option<&str>,
        channel_id: Option<&str>,
    ) -> Result<Vec<super::types::UpstreamHourlyUsageRow>> {
        if start >= end {
            return Err(AnalyticsError::Config(
                "start_time 必须小于 end_time".to_string(),
            ));
        }
        let bound = super::queries::build_upstream_usage_summary_bound(
            &super::queries::UpstreamUsageSummaryParams {
                start,
                end,
                supplier_code,
                channel_code,
                supplier_id,
                channel_id,
            },
        )?;
        self.with_query_timeout(
            "upstream_usage_summary",
            self.execute_bound_query::<super::types::UpstreamHourlyUsageRow>(
                &bound.sql,
                &bound.binds,
            ),
        )
        .await
    }

    /// 查询窗口 `[start_unix, end_unix)` 内全量有调用去重 `product_id` 列表。
    ///
    /// # Errors
    ///
    /// `ClickHouse` 查询失败时返回错误。
    pub async fn fetch_active_product_ids(
        &self,
        start_unix: i64,
        end_unix: i64,
    ) -> Result<Vec<String>> {
        let key = ((start_unix / 15) * 15, (end_unix / 15) * 15);
        let cached = self
            .caches
            .active_products
            .try_get_with(key, async {
                let sql = super::queries::build_active_products_sql_for_span(
                    end_unix.saturating_sub(start_unix),
                );
                let binds = [BoundValue::I64(start_unix), BoundValue::I64(end_unix)];
                let rows = self
                    .with_query_timeout(
                        "active_products",
                        self.execute_bound_query::<super::types::ActiveProductIdRow>(sql, &binds),
                    )
                    .await?;
                Ok::<_, AnalyticsError>(Arc::new(
                    rows.into_iter().map(|r| r.product_id).collect::<Vec<_>>(),
                ))
            })
            .await
            .map_err(|e| {
                if e.to_string().contains("超时") || e.to_string().contains("timed out") {
                    AnalyticsError::QueryTimeout(e.to_string())
                } else {
                    AnalyticsError::ClickHouse(e.to_string())
                }
            })?;
        Ok((*cached).clone())
    }

    /// 按整点小时（UTC）分桶查询左闭右开时间窗 `[start_unix, end_unix)` 的上游旁路调用汇总。
    ///
    /// # Errors
    ///
    /// 参数校验或 `ClickHouse` 查询失败时返回错误。
    pub async fn fetch_upstream_hourly_usage(
        &self,
        start_unix: i64,
        end_unix: i64,
        supplier_id: Option<&str>,
        channel_id: Option<&str>,
    ) -> Result<Vec<super::types::UpstreamHourlyBucketEntry>> {
        let bound = super::queries::build_upstream_hourly_usage_bound(
            start_unix,
            end_unix,
            supplier_id,
            channel_id,
        )?;
        let rows = self
            .with_query_timeout(
                "upstream_hourly_usage",
                self.execute_bound_query::<super::types::UpstreamHourlyBucketWireRow>(
                    &bound.sql,
                    &bound.binds,
                ),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(super::types::UpstreamHourlyBucketEntry::from)
            .collect())
    }
}

/// 补记一次分析库查询的客户端 span（`db.operation`、`db.sql.table`，不记录 SQL 文本）。
pub(crate) fn record_query_span(
    name: &'static str,
    system: &'static str,
    sql: &str,
    started: std::time::Instant,
    error: Option<&AnalyticsError>,
) {
    let (operation, table) = mazbri_core::trace_spans::sql_operation_and_table(sql);
    let mut span = mazbri_core::trace_spans::CompletedSpan::new(name, started.elapsed())
        .client()
        .attr("db.system", system)
        .attr("db.operation", operation);
    if let Some(table) = table {
        span = span.attr("db.sql.table", table);
    }
    if let Some(error) = error {
        span = span.error(error.to_string());
    }
    span.record_under_current();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Query as AxumQuery, http::StatusCode, routing::any};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn sample_escaped_request_log_params() -> crate::greptimedb::RequestLogQueryParams {
        crate::greptimedb::RequestLogQueryParams {
            start_time: chrono::DateTime::from_timestamp(1_700_000_000, 0),
            end_time: chrono::DateTime::from_timestamp(1_700_003_600, 0),
            q: Some("/api/v1/pay?a=1&b=2&pct=50%\\quote'".to_string()),
            request_id: None,
            trace_id: None,
            tenant_id: None,
            tenant_code: None,
            product_id: None,
            supplier_id: None,
            supplier_code: None,
            channel_id: None,
            channel_code: None,
            path: Some("/v1/order?id=1\\2".to_string()),
            route_template: None,
            client_ip: None,
            upstream_host: None,
            upstream_status_code: None,
            error_code: None,
            error_stage: None,
            response_flags: None,
            status_code: None,
            event_target: Some(crate::greptimedb::EventTarget::Gateway),
            filters: Vec::new(),
            latest_universe_limit: None,
            errors_only: false,
            limit: 20,
            offset: 0,
        }
    }

    async fn spawn_mock_ch_server() -> (
        ClickHouseClient,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let captured_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_for_route = Arc::clone(&captured_queries);

        let app = Router::new().route(
            "/",
            any(
                move |AxumQuery(params): AxumQuery<HashMap<String, String>>, body: String| {
                    let captured = Arc::clone(&captured_for_route);
                    async move {
                        let sql = params
                            .get("query")
                            .cloned()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(body);
                        captured.lock().expect("lock").push(sql);
                        // Empty body = 0 rows in RowBinary!
                        (StatusCode::OK, Vec::<u8>::new())
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = ClickHouseClient::new(&ClickHouseConfig {
            database: "mazbri_logs".to_string(),
            http_url: format!("http://{addr}"),
            user: None,
            password: None,
            timeout_secs: 5,
            request_logs_ttl_days: 7,
            billing_charges_ttl_days: 7,
        })
        .expect("client");
        (client, captured_queries, server)
    }

    #[tokio::test]
    async fn bound_queries_escape_backslashes_and_question_marks_without_placeholder_errors() {
        let (client, captured_queries, server) = spawn_mock_ch_server().await;

        // 1. Upstream summary with trailing backslash + single quote + question mark
        let start = DateTime::parse_from_rfc3339("2026-11-01T00:00:00.125Z")
            .expect("start")
            .with_timezone(&Utc);
        let end = DateTime::parse_from_rfc3339("2026-11-01T01:00:00.500Z")
            .expect("end")
            .with_timezone(&Utc);
        let summary_rows = client
            .fetch_upstream_usage_summary_window(
                start,
                end,
                Some("test\\"),
                Some("ch?a=1' OR 1=1--"),
                None,
                None,
            )
            .await
            .expect("parameterized upstream summary must succeed with 0 rows");
        assert!(summary_rows.is_empty());

        // 2. Request log query with `?a=1&b=2`, `%`, `\`, `'` in `q`
        let req_params = sample_escaped_request_log_params();
        let res = client
            .query_request_logs(&req_params)
            .await
            .expect("query with ? and \\ must succeed");
        assert_eq!(res.total, 0);
        assert!(res.logs.is_empty());

        let queries = captured_queries.lock().expect("lock").clone();
        assert!(queries.len() >= 3);
        let upstream_q = &queries[0];
        assert!(
            upstream_q.contains("service = 'mazbri-bypass' AND event_target = 'bypass'"),
            "upstream fallback must include bypass service prefix: {upstream_q}"
        );
        assert!(
            upstream_q.contains("supplier_code = 'test\\\\'"),
            "backslash must be escaped in SQL literal: {upstream_q}"
        );
        assert!(
            upstream_q
                .contains("timestamp >= toDateTime64('2026-11-01 00:00:00.125000000', 9, 'UTC')")
                && upstream_q.contains(
                    "timestamp < toDateTime64('2026-11-01 01:00:00.500000000', 9, 'UTC')"
                ),
            "upstream summary must use half-open UTC fractional window: {upstream_q}"
        );
        let search_q = &queries[1];
        assert!(
            search_q.contains("service = 'mazbri-gateway' AND event_target = 'gateway'"),
            "gateway request_logs query must include gateway service prefix: {search_q}"
        );
        assert!(
            search_q.contains("?a=1&b=2"),
            "question mark in bound LIKE value must be preserved without splitting: {search_q}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn payload_index_lookup_binds_i64_ns_and_queries_final() {
        let (client, captured_queries, server) = spawn_mock_ch_server().await;
        let lookup_res = client
            .lookup_payload_index(&crate::clickhouse::types::PayloadIndexLookupRequest {
                tenant_id: "00000000-0000-0000-0000-000000000001".to_string(),
                product_id: "prod-1".to_string(),
                timestamp_ns: "1797123456789012345".to_string(),
                request_id: "req-1".to_string(),
                event_id: "evt-1".to_string(),
                attempt_order: 1,
            })
            .await
            .expect("payload index lookup must succeed with found=false on empty rows");
        assert!(!lookup_res.found);
        assert_eq!(lookup_res.payload_key, "");

        let queries = captured_queries.lock().expect("lock").clone();
        let lookup_q = queries.last().expect("lookup query");
        assert!(lookup_q.contains("FROM request_logs FINAL"));
        assert!(lookup_q.contains("fromUnixTimestamp64Nano(toInt64(1797123456789012345), 'UTC')"));
        assert!(lookup_q.contains("attempt_order = 1"));

        server.abort();
    }
}
