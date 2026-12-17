//! 隔离管理探针口：仅供 mgmt 工作台 business/live 试调。
//!
//! - 明文 HTTP（docker 内网），`Authorization: Bearer <mgmt_probe_token>`
//! - 只暴露 [`MGMT_PROBE_INVOKE_PATH`]，复用与 gRPC Execute 同源内核的 `execute_probe_invoke`
//! - 请求/响应 JSON 只用 `mazbri_upstream_contracts::mgmt_probe` 共享类型
//! - 不改配置、不发证、不碰租户 8888 mTLS 数据面

use crate::config::MgmtProbeConfig;
use crate::service::MazbriBypassServiceImpl;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use mazbri_upstream_contracts::mgmt_probe::{
    MGMT_PROBE_INVOKE_PATH, ProbeInvokeRequest, ProbeInvokeResponse,
};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tracing::info;

/// 探针 handler 背后的 invoke 执行面；生产实现为 [`MazbriBypassServiceImpl`]。
pub trait ProbeExecutor: Clone + Send + Sync + 'static {
    fn execute_probe_invoke(
        &self,
        req: ProbeInvokeRequest,
    ) -> impl Future<Output = ProbeInvokeResponse> + Send;
}

impl ProbeExecutor for MazbriBypassServiceImpl {
    fn execute_probe_invoke(
        &self,
        req: ProbeInvokeRequest,
    ) -> impl Future<Output = ProbeInvokeResponse> + Send {
        MazbriBypassServiceImpl::execute_probe_invoke(self, req)
    }
}

#[derive(Clone)]
struct ProbeState<E> {
    executor: E,
    token: Arc<str>,
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn token_matches(expected: &str, presented: &str) -> bool {
    let a = expected.as_bytes();
    let b = presented.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

async fn invoke_handler<E: ProbeExecutor>(
    State(state): State<ProbeState<E>>,
    headers: HeaderMap,
    Json(body): Json<ProbeInvokeRequest>,
) -> impl IntoResponse {
    let Some(presented) = extract_bearer(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "missing_bearer_token"})),
        )
            .into_response();
    };
    if !token_matches(state.token.as_ref(), presented) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid_token"})),
        )
            .into_response();
    }
    let response = state.executor.execute_probe_invoke(body).await;
    (StatusCode::OK, Json(response)).into_response()
}

/// 单次管理探针请求体上限（容纳 <=2 MiB `payload_json` + `egress_spec_json` + `supplier_config_json`）。
const MAX_MGMT_PROBE_BODY_BYTES: usize = 4 * 1024 * 1024;

/// 探针路由（token 鉴权 + 单一 invoke 路径 + 请求级 panic 隔离）。
fn router<E: ProbeExecutor>(token: &str, executor: E) -> Router {
    let state = ProbeState {
        executor,
        token: Arc::from(token),
    };
    let base = Router::new()
        .route(
            MGMT_PROBE_INVOKE_PATH,
            post(invoke_handler::<E>).layer(DefaultBodyLimit::max(MAX_MGMT_PROBE_BODY_BYTES)),
        )
        .with_state(state);
    mazbri_service::apply_http_resilience_layers(base)
}

/// 在独立端口启动管理探针 HTTP 服务；与 8888 mTLS gRPC 并行。
///
/// # Errors
///
/// 绑定失败或服务异常退出时返回错误。
pub async fn serve(
    cfg: &MgmtProbeConfig,
    service: MazbriBypassServiceImpl,
    shutdown: mazbri_service::CancellationToken,
) -> anyhow::Result<()> {
    let addr = SocketAddr::new(cfg.host.parse()?, cfg.port);
    let app = router(&cfg.mgmt_probe_token, service);
    info!(
        %addr,
        path = MGMT_PROBE_INVOKE_PATH,
        "mazbri-bypass mgmt probe HTTP listening (token auth, internal only)"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await
        .map_err(|e| anyhow::anyhow!("mgmt probe server error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use mazbri_upstream_contracts::mgmt_probe::{
        ProbeInvokeRequest, ProbeTrace, ProbeUpstreamMeta,
    };
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    const TEST_TOKEN: &str = "unit-test-probe-token";

    #[derive(Clone)]
    struct FakeExecutor;

    impl ProbeExecutor for FakeExecutor {
        fn execute_probe_invoke(
            &self,
            req: ProbeInvokeRequest,
        ) -> impl Future<Output = ProbeInvokeResponse> + Send {
            let mut response_headers = BTreeMap::new();
            response_headers.insert("x-upstream-trace".into(), "ut-1".into());
            std::future::ready(ProbeInvokeResponse {
                success: true,
                error: String::new(),
                biz_error: None,
                payload_json: format!("{{\"channel\":\"{}\"}}", req.channel_id),
                upstream_meta: Some(ProbeUpstreamMeta {
                    status: 200,
                    url: "http://upstream.invalid/x".into(),
                    adapter: "http_json".into(),
                    upstream_wire_ms: 42,
                    upstream_request_id: "up-req-1".into(),
                    method: "POST".into(),
                    path: "/x".into(),
                    protocol: "HTTP/1.1".into(),
                    upstream_wire_us: 42_000,
                }),
                internal_retries: 0,
                retry_reasons: Vec::new(),
                response_headers,
                stages_json: "[{\"name\":\"http_call\",\"ok\":true,\"latency_ms\":42}]".into(),
                trace_id: "0123456789abcdef0123456789abcdef".into(),
            })
        }
    }

    fn probe_request() -> ProbeInvokeRequest {
        ProbeInvokeRequest {
            product_id: "mgmt-probe".into(),
            tenant_id: "mgmt-probe".into(),
            channel_id: "CH-1".into(),
            request_id: "req-1".into(),
            trace: ProbeTrace {
                request_id: "req-1".into(),
                trace_id: "req-1".into(),
                span_id: "span-1".into(),
                parent_span_id: String::new(),
                sampled: true,
            },
            timeout_ms: 1000,
            payload_json: "{}".into(),
            egress_spec_hash: String::new(),
            egress_spec_json: "{}".into(),
            supplier_id: "s".into(),
            supplier_code: "S".into(),
            supplier_config_hash: String::new(),
            supplier_config_json: "{}".into(),
            attempt_order: 1,
            tenant_code: String::new(),
            channel_code: String::new(),
            supplier_secret_owner_kind: mazbri_core::SECRET_OWNER_KIND_SUPPLIER.into(),
            supplier_secret_owner_id: "s".into(),
            egress_secret_owner_kind: mazbri_core::SECRET_OWNER_KIND_CHANNEL.into(),
            egress_secret_owner_id: "CH-1".into(),
        }
    }

    async fn call(auth: Option<&str>, body: String) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::post(MGMT_PROBE_INVOKE_PATH)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(a) = auth {
            builder = builder.header(axum::http::header::AUTHORIZATION, a);
        }
        let resp = router(TEST_TOKEN, FakeExecutor)
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, bytes.to_vec())
    }

    #[tokio::test]
    async fn handler_body_decodes_as_shared_contract() {
        let body = serde_json::to_string(&probe_request()).unwrap();
        let (status, bytes) = call(Some(&format!("Bearer {TEST_TOKEN}")), body).await;
        assert_eq!(status, StatusCode::OK);
        let parsed: ProbeInvokeResponse = serde_json::from_slice(&bytes).unwrap();
        assert!(parsed.success);
        assert_eq!(parsed.payload_json, "{\"channel\":\"CH-1\"}");
        assert_eq!(parsed.upstream_meta.expect("meta").upstream_wire_ms, 42);
    }

    #[tokio::test]
    async fn handler_rejects_missing_or_wrong_token() {
        let body = serde_json::to_string(&probe_request()).unwrap();
        let (status, _) = call(None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(Some("Bearer wrong"), body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn handler_rejects_request_outside_contract() {
        let mut value = serde_json::to_value(probe_request()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), serde_json::Value::Bool(true));
        let (status, _) = call(Some(&format!("Bearer {TEST_TOKEN}")), value.to_string()).await;
        assert!(status.is_client_error(), "{status}");
    }

    #[derive(Clone)]
    struct PanickingExecutor {
        observed: Arc<std::sync::Mutex<Option<mazbri_core::panic_policy::PanicDisposition>>>,
    }

    impl ProbeExecutor for PanickingExecutor {
        async fn execute_probe_invoke(&self, _req: ProbeInvokeRequest) -> ProbeInvokeResponse {
            tokio::task::yield_now().await;
            *self.observed.lock().expect("lock") =
                Some(mazbri_core::panic_policy::PanicDisposition::current());
            panic!("boom");
        }
    }

    #[tokio::test]
    async fn handler_contains_panic_and_returns_500_json_with_request_id() {
        let observed = Arc::new(std::sync::Mutex::new(None));
        let app = router(
            TEST_TOKEN,
            PanickingExecutor {
                observed: Arc::clone(&observed),
            },
        );
        let body = serde_json::to_string(&probe_request()).unwrap();
        let resp = app
            .oneshot(
                Request::post(MGMT_PROBE_INVOKE_PATH)
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .header(
                        axum::http::header::AUTHORIZATION,
                        format!("Bearer {TEST_TOKEN}"),
                    )
                    .header("x-request-id", "probe-panic-req-1")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            resp.headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("probe-panic-req-1")
        );
        assert_eq!(
            *observed.lock().expect("lock"),
            Some(mazbri_core::panic_policy::PanicDisposition::Recovered)
        );
        let bytes = to_bytes(resp.into_body(), 4096).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["request_id"], "probe-panic-req-1");
    }

    #[tokio::test]
    async fn handler_accepts_2_5_mib_payload_and_rejects_over_4_mib() {
        let mut req_ok = probe_request();
        req_ok.payload_json = format!(r#"{{"blob":"{}"}}"#, "A".repeat(2_600_000));
        let body_ok = serde_json::to_string(&req_ok).unwrap();
        assert!(body_ok.len() > 2 * 1024 * 1024 && body_ok.len() < MAX_MGMT_PROBE_BODY_BYTES);
        let (status_ok, _) = call(Some(&format!("Bearer {TEST_TOKEN}")), body_ok).await;
        assert_eq!(status_ok, StatusCode::OK);

        let mut req_too_big = probe_request();
        req_too_big.payload_json = format!(r#"{{"blob":"{}"}}"#, "A".repeat(4_300_000));
        let body_too_big = serde_json::to_string(&req_too_big).unwrap();
        assert!(body_too_big.len() > MAX_MGMT_PROBE_BODY_BYTES);
        let (status_big, _) = call(Some(&format!("Bearer {TEST_TOKEN}")), body_too_big).await;
        assert_eq!(status_big, StatusCode::PAYLOAD_TOO_LARGE);
    }
}
