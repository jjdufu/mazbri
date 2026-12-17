use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use reqwest::Client;
use serde::Deserialize;

pub const INTERNAL_TOKEN_HEADER: &str = "x-mazbri-internal-token";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct AnalyticsClientConfig {
    pub url: String,
    #[serde(default)]
    pub internal_token: String,
    pub connect_timeout_secs: u64,
    pub read_timeout_secs: u64,
    /// analytics 不可达时返回给前端的 `Retry-After`（秒）。
    pub retry_after_secs: u64,
}
impl std::fmt::Debug for AnalyticsClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalyticsClientConfig")
            .field("url", &self.url)
            .field(
                "internal_token",
                &if self.internal_token.is_empty() {
                    ""
                } else {
                    "***"
                },
            )
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("read_timeout_secs", &self.read_timeout_secs)
            .field("retry_after_secs", &self.retry_after_secs)
            .finish()
    }
}
impl Default for AnalyticsClientConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            internal_token: String::new(),
            connect_timeout_secs: 5,
            read_timeout_secs: 35,
            retry_after_secs: 5,
        }
    }
}

/// 调用 analytics 的失败分类。`Display` 不含内部 URL，可安全写入日志与持久化字段。
#[derive(Debug, thiserror::Error)]
pub enum AnalyticsError {
    /// 查询超时（客户端读超时或上游返回 504）。
    #[error("analytics 查询超时: {detail}")]
    Timeout { detail: String },
    /// 连接失败、DNS 等：analytics 未就绪。
    #[error("analytics 不可达: {source}")]
    Unavailable {
        #[source]
        source: reqwest::Error,
        retry_after_secs: u64,
    },
    /// 响应体不是 JSON（启动中、反代页、空体等）。
    #[error("analytics 响应不是 JSON（HTTP {status}）")]
    BadResponse { status: StatusCode },
    /// analytics 返回了 JSON 错误体（4xx / 5xx）。
    #[error("analytics 返回 HTTP {status}")]
    Upstream {
        status: StatusCode,
        body: serde_json::Value,
    },
}

pub type AnalyticsResult<T> = Result<T, AnalyticsError>;

/// 前端可见的错误码：analytics 查询超时。
pub const ANALYTICS_TIMEOUT_CODE: &str = "ANALYTICS_TIMEOUT";
/// 前端可见的错误码：analytics 不可达。
pub const ANALYTICS_UNAVAILABLE_CODE: &str = "ANALYTICS_UNAVAILABLE";
/// 前端可见的错误码：analytics 响应异常（非 JSON 或 5xx）。
pub const ANALYTICS_BAD_GATEWAY_CODE: &str = "ANALYTICS_BAD_GATEWAY";

impl AnalyticsError {
    /// 映射到 mgmt 对前端的 HTTP 状态。
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            Self::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream { status, .. } if status.is_client_error() => *status,
            Self::BadResponse { .. } | Self::Upstream { .. } => StatusCode::BAD_GATEWAY,
        }
    }

    /// 统一的前端响应：超时 → 504；不可达 → 503 + `Retry-After`；非 JSON / 5xx → 502；4xx 原样透传。
    /// 只返回中文提示，不带内部 URL 与错误链（细节写日志）。
    #[must_use]
    pub fn into_response(self, what: &str) -> Response {
        let status = self.status();
        match &self {
            Self::Timeout { .. } => {
                tracing::warn!(error = %self, what, "analytics 查询超时");
                crate::response::coded_err(
                    status,
                    ANALYTICS_TIMEOUT_CODE,
                    format!("{what}超时，请缩小时间范围后重试"),
                    &serde_json::json!({}),
                )
            }
            Self::Upstream { status: up, body } if up.is_client_error() => {
                tracing::info!(%up, what, "analytics 拒绝请求，透传 4xx");
                let message = body
                    .get("message")
                    .or_else(|| body.get("error"))
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| format!("{what}参数无效"), str::to_string);
                crate::response::ApiResponse::err(status, message)
            }
            Self::Unavailable {
                retry_after_secs, ..
            } => {
                tracing::warn!(error = %self, what, "analytics 未就绪");
                let mut response = crate::response::coded_err(
                    status,
                    ANALYTICS_UNAVAILABLE_CODE,
                    format!("{what}失败：analytics 未就绪，请稍后重试"),
                    &serde_json::json!({ "retry_after_secs": retry_after_secs }),
                );
                if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                    response.headers_mut().insert(header::RETRY_AFTER, value);
                }
                response
            }
            Self::BadResponse { .. } | Self::Upstream { .. } => {
                tracing::warn!(error = %self, what, "analytics 响应异常");
                crate::response::coded_err(
                    status,
                    ANALYTICS_BAD_GATEWAY_CODE,
                    format!("{what}失败：analytics 响应异常"),
                    &serde_json::json!({}),
                )
            }
        }
    }
}

pub struct AnalyticsHttpClient {
    client: Client,
    base_url: String,
    retry_after_secs: u64,
    internal_token: Option<HeaderValue>,
}
impl AnalyticsHttpClient {
    /// # Errors
    ///
    /// reqwest 客户端构建失败或 `internal_token` 含非法 HTTP 头字符时返回错误。
    pub fn new(config: &AnalyticsClientConfig) -> anyhow::Result<Self> {
        use anyhow::Context;
        let internal_token = if config.internal_token.is_empty() {
            None
        } else {
            anyhow::ensure!(
                !config.internal_token.chars().any(char::is_whitespace),
                "analytics.internal_token 不能包含空白字符"
            );
            Some(
                HeaderValue::from_str(&config.internal_token)
                    .context("analytics.internal_token 含非法 HTTP 头字符")?,
            )
        };
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(config.connect_timeout_secs))
            .timeout(std::time::Duration::from_secs(config.read_timeout_secs))
            .build()
            .context("创建 AnalyticsHttpClient 失败")?;
        Ok(Self {
            client,
            base_url: config.url.trim_end_matches('/').to_string(),
            retry_after_secs: config.retry_after_secs,
            internal_token,
        })
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn metrics_overview(
        &self,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/metrics/overview", params).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn slo_status(&self) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/slo/status", &[]).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn metrics_catalog(&self) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/metrics/catalog", &[]).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn metrics_services_health(&self) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/metrics/services/health", &[]).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn metrics_topology(
        &self,
        start: Option<i64>,
        end: Option<i64>,
    ) -> AnalyticsResult<serde_json::Value> {
        let mut params = Vec::new();
        if let Some(start) = start {
            params.push(("start", start.to_string()));
        }
        if let Some(end) = end {
            params.push(("end", end.to_string()));
        }
        self.get_json("/api/v1/metrics/topology", &params).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn metric_timeseries(
        &self,
        metric: &str,
        start: i64,
        end: i64,
        step: Option<u64>,
        service: Option<&str>,
        instance: Option<&str>,
    ) -> AnalyticsResult<serde_json::Value> {
        let mut params = vec![
            ("metric", metric.to_string()),
            ("start", start.to_string()),
            ("end", end.to_string()),
        ];
        if let Some(step) = step {
            params.push(("step", step.to_string()));
        }
        if let Some(service) = service {
            params.push(("service", service.to_string()));
        }
        if let Some(instance) = instance {
            params.push(("instance", instance.to_string()));
        }
        self.get_json("/api/v1/metrics/timeseries", &params).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn query_request_logs(
        &self,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/request/query", params).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn request_histogram(
        &self,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/request/histogram", params).await
    }
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn request_stages(
        &self,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        self.get_json("/api/v1/request/stages", params).await
    }
    /// 按 `request_ids` 批量查询 `ClickHouse` `billing_charges FINAL` 实扣凭证，
    /// 并对未命中请求回查 `request_logs FINAL` 解析 `event_id` 供秒级空窗兜底。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn billing_charges_by_request_ids(
        &self,
        request_ids: &[String],
        start: i64,
        end: i64,
        tenant_ids: Option<&[uuid::Uuid]>,
    ) -> AnalyticsResult<AnalyticsBillingChargesByRequestIdsResponse> {
        let tenant_id_strs: Option<Vec<String>> = tenant_ids
            .filter(|ids| !ids.is_empty())
            .map(|ids| ids.iter().map(uuid::Uuid::to_string).collect());
        let body = serde_json::json!({
            "request_ids": request_ids,
            "start": start,
            "end": end,
            "tenant_ids": tenant_id_strs,
        });
        let req = self
            .client
            .post(format!(
                "{}/api/v1/billing-charges/by-request-ids",
                self.base_url
            ))
            .json(&body);
        let value = self.execute(req).await?;
        serde_json::from_value(value).map_err(|_| AnalyticsError::BadResponse {
            status: StatusCode::OK,
        })
    }

    /// 按产品汇总 `ClickHouse` `billing_charges FINAL` 在 `[start, end)` 内的正额实扣。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn billing_charges_product_summary(
        &self,
        start: i64,
        end: i64,
    ) -> AnalyticsResult<AnalyticsBillingChargesProductSummaryResponse> {
        let body = serde_json::json!({
            "start": start,
            "end": end,
        });
        let req = self
            .client
            .post(format!(
                "{}/api/v1/billing-charges/product-summary",
                self.base_url
            ))
            .json(&body);
        let value = self.execute(req).await?;
        serde_json::from_value(value).map_err(|_| AnalyticsError::BadResponse {
            status: StatusCode::OK,
        })
    }

    /// 按整点小时（UTC）分桶获取左闭右开 `[start_time, end_time)` 的上游调用统计。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn fetch_upstream_hourly_usage(
        &self,
        start_time: &str,
        end_time: &str,
        supplier_id: Option<&str>,
        channel_id: Option<&str>,
    ) -> AnalyticsResult<serde_json::Value> {
        let mut params = vec![
            ("start_time", start_time.to_string()),
            ("end_time", end_time.to_string()),
        ];
        if let Some(si) = supplier_id {
            params.push(("supplier_id", si.to_string()));
        }
        if let Some(ci) = channel_id {
            params.push(("channel_id", ci.to_string()));
        }
        self.get_json("/api/v1/analytics/upstream-billing/hourly", &params)
            .await
    }

    /// 获取窗口 `[start, end)`（Unix 秒）内全量有调用去重 `product_id` 列表。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn fetch_active_product_ids(
        &self,
        start: i64,
        end: i64,
    ) -> AnalyticsResult<Vec<String>> {
        let params = [("start", start.to_string()), ("end", end.to_string())];
        let val = self
            .get_json("/api/v1/olap/active-products", &params)
            .await?;
        Ok(val
            .get("product_ids")
            .and_then(serde_json::Value::as_array)
            .map_or_else(Vec::new, |arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            }))
    }

    /// 转发 OLAP 模板查询。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn olap_query(&self, body: &serde_json::Value) -> AnalyticsResult<serde_json::Value> {
        let req = self
            .client
            .post(format!("{}/api/v1/olap/query", self.base_url))
            .json(body);
        self.execute(req).await
    }

    /// trace 检索、详情与服务依赖转发。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn traces(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        self.get_json(&format!("/api/v1/traces{path}"), params)
            .await
    }

    /// 精确点查 `request_logs FINAL` 载荷索引（含 `payload_key` 与双 SHA-256，仅供静默报文库使用）。
    ///
    /// # Errors
    ///
    /// 见 [`AnalyticsError`]。
    pub async fn lookup_payload_index(
        &self,
        req: &PayloadIndexLookupRequest,
    ) -> AnalyticsResult<PayloadIndexLookupResponse> {
        let builder = self
            .client
            .post(format!(
                "{}/api/v1/internal/request/payload-index",
                self.base_url
            ))
            .json(req);
        let value = self.execute(builder).await?;
        serde_json::from_value(value).map_err(|_| AnalyticsError::BadResponse {
            status: StatusCode::OK,
        })
    }

    fn url_with_query(&self, path: &str, params: &[(&str, String)]) -> String {
        let query = params
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    urlencoding::encode(key),
                    urlencoding::encode(value)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        if query.is_empty() {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}{}?{}", self.base_url, path, query)
        }
    }

    async fn get_json(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> AnalyticsResult<serde_json::Value> {
        let req = self.client.get(self.url_with_query(path, params));
        self.execute(req).await
    }

    /// 先读状态码，再解析 JSON：传输失败 → `Unavailable`；非 JSON → `BadResponse`；
    /// 非 2xx → `Upstream`。
    async fn execute(
        &self,
        mut req: reqwest::RequestBuilder,
    ) -> AnalyticsResult<serde_json::Value> {
        if let Some(ref token) = self.internal_token {
            req = req.header(INTERNAL_TOKEN_HEADER, token.clone());
        }
        let map_transport_err = |e: reqwest::Error| {
            let clean = e.without_url();
            if clean.is_timeout() {
                AnalyticsError::Timeout {
                    detail: clean.to_string(),
                }
            } else {
                AnalyticsError::Unavailable {
                    source: clean,
                    retry_after_secs: self.retry_after_secs,
                }
            }
        };
        let resp = req.send().await.map_err(map_transport_err)?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(map_transport_err)?;
        classify_response(status, &bytes)
    }
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct AnalyticsBillingChargeRecord {
    pub event_id: String,
    pub request_id: String,
    pub tenant_id: String,
    pub product_id: String,
    pub billable_units: i64,
    pub billable_amount: String,
    pub recorded_at_ms: i64,
    pub charged_at_ms: i64,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct AnalyticsBillingChargeFallbackRequest {
    pub request_id: String,
    pub event_id: String,
    pub tenant_id: String,
    pub product_id: String,
    pub price: String,
    pub billable: u8,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
pub struct AnalyticsBillingChargesByRequestIdsResponse {
    pub charges: Vec<AnalyticsBillingChargeRecord>,
    pub fallback_requests: Vec<AnalyticsBillingChargeFallbackRequest>,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct AnalyticsBillingChargeProductSummaryRow {
    pub product_id: String,
    pub billable_call_count: i64,
    pub billable_amount: String,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
pub struct AnalyticsBillingChargesProductSummaryResponse {
    pub rows: Vec<AnalyticsBillingChargeProductSummaryRow>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PayloadIndexLookupRequest {
    pub tenant_id: String,
    pub product_id: String,
    pub timestamp_ns: String,
    pub request_id: String,
    pub event_id: String,
    pub attempt_order: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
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

fn classify_response(status: StatusCode, bytes: &[u8]) -> AnalyticsResult<serde_json::Value> {
    if status == StatusCode::GATEWAY_TIMEOUT {
        let detail = serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("error"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "upstream 504 gateway timeout".to_string());
        return Err(AnalyticsError::Timeout { detail });
    }
    let body: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| AnalyticsError::BadResponse { status })?;
    if status.is_success() {
        Ok(body)
    } else {
        Err(AnalyticsError::Upstream { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    #[test]
    fn classify_success_and_errors() {
        assert!(classify_response(StatusCode::OK, br#"{"a":1}"#).is_ok());
        assert!(matches!(
            classify_response(StatusCode::OK, b"<html>"),
            Err(AnalyticsError::BadResponse { .. })
        ));
        assert!(matches!(
            classify_response(StatusCode::SERVICE_UNAVAILABLE, b""),
            Err(AnalyticsError::BadResponse { status }) if status == StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(matches!(
            classify_response(StatusCode::NOT_FOUND, br#"{"message":"x"}"#),
            Err(AnalyticsError::Upstream { status, .. }) if status == StatusCode::NOT_FOUND
        ));
    }

    #[tokio::test]
    async fn client_error_is_passed_through() {
        let err = AnalyticsError::Upstream {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: serde_json::json!({"message": "模板不存在"}),
        };
        let resp = err.into_response("OLAP 查询");
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(resp).await["error"], "模板不存在");
    }

    #[tokio::test]
    async fn server_error_and_non_json_become_502() {
        let err = AnalyticsError::Upstream {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: serde_json::json!({"message": "db down at http://internal:1"}),
        };
        let resp = err.into_response("指标总览");
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body = body_json(resp).await;
        assert_eq!(body["code"], ANALYTICS_BAD_GATEWAY_CODE);
        assert!(!body.to_string().contains("internal"));

        let resp = AnalyticsError::BadResponse {
            status: StatusCode::OK,
        }
        .into_response("指标总览");
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn unreachable_becomes_503_with_retry_after() {
        // 绑定临时端口后立即释放：该端口无监听，连接被拒绝。
        let addr = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .and_then(|l| l.local_addr())
            .expect("ephemeral port");
        let client = AnalyticsHttpClient::new(&AnalyticsClientConfig {
            url: format!("http://{addr}"),
            internal_token: String::new(),
            connect_timeout_secs: 1,
            read_timeout_secs: 1,
            retry_after_secs: 7,
        })
        .expect("client");
        let err = client.metrics_overview(&[]).await.expect_err("must fail");
        assert!(matches!(err, AnalyticsError::Unavailable { .. }));
        assert!(!err.to_string().contains(&addr.to_string()));
        let resp = err.into_response("指标总览");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        let body = body_json(resp).await;
        assert_eq!(body["code"], ANALYTICS_UNAVAILABLE_CODE);
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("analytics 未就绪")
        );
    }

    #[tokio::test]
    async fn sends_internal_token_header_when_configured() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = axum::Router::new().route(
            "/api/v1/slo/status",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                let tok = headers
                    .get(INTERNAL_TOKEN_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                axum::Json(serde_json::json!({ "token": tok }))
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let cfg = AnalyticsClientConfig {
            url: format!("http://{addr}"),
            internal_token: "mgmt-to-analytics-secret".to_string(),
            connect_timeout_secs: 2,
            read_timeout_secs: 2,
            retry_after_secs: 5,
        };
        assert!(!format!("{cfg:?}").contains("mgmt-to-analytics-secret"));
        let client = AnalyticsHttpClient::new(&cfg).expect("client");
        let res = client.slo_status().await.expect("ok");
        assert_eq!(res["token"], "mgmt-to-analytics-secret");
        server.abort();
    }
}
