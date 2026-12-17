//! 统一的 HTTP `TraceLayer`：探针接口（`/health`、`/ready`）返回 503 是预期的状态上报，
//! 不归类为失败，因此 tower-http 不会为其打 ERROR 级 "response failed"；
//! 其它接口的 5xx 仍按 `ServerErrorsAsFailures` 记为失败（ERROR）。
//! 同时对 `/v1/files/*` 受控下载短链统一脱敏为 `/v1/files/[REDACTED].pdf`，
//! 并对 `/api/v1/mgmt/stats/calls/payload*` 静默路径完全关闭外层日志输出。

use crate::middleware::{REDACTED_FILE_PATH, is_redacted_file_path, is_silent_payload_path};
use axum::http::{Request, Response, StatusCode};
use std::fmt::Display;
use std::time::Duration;
use tower_http::classify::{
    ClassifiedResponse, ClassifyResponse, MakeClassifier, NeverClassifyEos, ServerErrorsAsFailures,
    ServerErrorsFailureClass,
};
use tower_http::trace::{
    DefaultMakeSpan, DefaultOnBodyChunk, DefaultOnEos, DefaultOnFailure, DefaultOnRequest,
    DefaultOnResponse, MakeSpan, OnFailure, OnRequest, OnResponse, TraceLayer,
};
use tracing::Span;

/// 探针接口返回 503 属于预期的状态上报，不是服务端故障。
pub(crate) fn is_probe_unavailable(path: &str, status: StatusCode) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE && matches!(path, "/health" | "/ready")
}

/// 按请求路径生成分类器：探针路径的 503 视为成功，其余沿用 `ServerErrorsAsFailures`。
#[derive(Clone, Copy, Debug, Default)]
pub struct ProbeAwareMakeClassifier;

/// 单个请求的分类器，见 [`ProbeAwareMakeClassifier`]。
#[derive(Clone, Copy, Debug)]
pub struct ProbeAwareClassifier {
    probe: bool,
}

impl MakeClassifier for ProbeAwareMakeClassifier {
    type Classifier = ProbeAwareClassifier;
    type FailureClass = ServerErrorsFailureClass;
    type ClassifyEos = NeverClassifyEos<ServerErrorsFailureClass>;

    fn make_classifier<B>(&self, req: &Request<B>) -> Self::Classifier {
        ProbeAwareClassifier {
            probe: matches!(req.uri().path(), "/health" | "/ready"),
        }
    }
}

impl ClassifyResponse for ProbeAwareClassifier {
    type FailureClass = ServerErrorsFailureClass;
    type ClassifyEos = NeverClassifyEos<ServerErrorsFailureClass>;

    fn classify_response<B>(
        self,
        res: &Response<B>,
    ) -> ClassifiedResponse<Self::FailureClass, Self::ClassifyEos> {
        if self.probe && res.status() == StatusCode::SERVICE_UNAVAILABLE {
            return ClassifiedResponse::Ready(Ok(()));
        }
        ServerErrorsAsFailures::new().classify_response(res)
    }

    fn classify_error<E: Display + 'static>(self, error: &E) -> Self::FailureClass {
        ServerErrorsAsFailures::new().classify_error(error)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RedactingMakeSpan;

impl<B> MakeSpan<B> for RedactingMakeSpan {
    fn make_span(&mut self, request: &Request<B>) -> Span {
        let path = request.uri().path();
        if is_silent_payload_path(path) {
            return Span::none();
        }
        if is_redacted_file_path(path) {
            return tracing::debug_span!(
                "request",
                method = %request.method(),
                uri = REDACTED_FILE_PATH,
                version = ?request.version(),
            );
        }
        DefaultMakeSpan::new().make_span(request)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SilentAwareOnRequest;

impl<B> OnRequest<B> for SilentAwareOnRequest {
    fn on_request(&mut self, request: &Request<B>, span: &Span) {
        if span.is_none() {
            return;
        }
        DefaultOnRequest::new().on_request(request, span);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SilentAwareOnResponse;

impl<B> OnResponse<B> for SilentAwareOnResponse {
    fn on_response(self, response: &Response<B>, latency: Duration, span: &Span) {
        if span.is_none() {
            return;
        }
        DefaultOnResponse::new().on_response(response, latency, span);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SilentAwareOnFailure;

impl OnFailure<ServerErrorsFailureClass> for SilentAwareOnFailure {
    fn on_failure(
        &mut self,
        failure_classification: ServerErrorsFailureClass,
        latency: Duration,
        span: &Span,
    ) {
        if span.is_none() {
            return;
        }
        DefaultOnFailure::new().on_failure(failure_classification, latency, span);
    }
}

/// 替代 `TraceLayer::new_for_http()`，所有 HTTP 服务统一使用。
#[must_use]
pub fn http_trace_layer() -> TraceLayer<
    ProbeAwareMakeClassifier,
    RedactingMakeSpan,
    SilentAwareOnRequest,
    SilentAwareOnResponse,
    DefaultOnBodyChunk,
    DefaultOnEos,
    SilentAwareOnFailure,
> {
    TraceLayer::new(ProbeAwareMakeClassifier)
        .make_span_with(RedactingMakeSpan)
        .on_request(SilentAwareOnRequest)
        .on_response(SilentAwareOnResponse)
        .on_failure(SilentAwareOnFailure)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(path: &str, status: StatusCode) -> bool {
        let req = Request::builder().uri(path).body(()).unwrap();
        let res = Response::builder().status(status).body(()).unwrap();
        match ProbeAwareMakeClassifier
            .make_classifier(&req)
            .classify_response(&res)
        {
            ClassifiedResponse::Ready(r) => r.is_ok(),
            ClassifiedResponse::RequiresEos(_) => unreachable!(),
        }
    }

    #[test]
    fn probe_503_is_not_failure() {
        assert!(classify("/health", StatusCode::SERVICE_UNAVAILABLE));
        assert!(classify("/ready", StatusCode::SERVICE_UNAVAILABLE));
        assert!(classify("/health?x=1", StatusCode::SERVICE_UNAVAILABLE));
    }

    #[test]
    fn other_5xx_still_failure() {
        assert!(!classify("/health", StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!classify("/v1/chat", StatusCode::SERVICE_UNAVAILABLE));
        assert!(!classify("/healthz", StatusCode::SERVICE_UNAVAILABLE));
        assert!(classify("/v1/chat", StatusCode::OK));
        assert!(classify("/v1/chat", StatusCode::NOT_FOUND));
    }

    #[test]
    fn probe_predicate() {
        assert!(is_probe_unavailable(
            "/ready",
            StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!is_probe_unavailable("/ready", StatusCode::BAD_GATEWAY));
    }

    #[tokio::test]
    async fn http_trace_layer_redacts_files_and_silences_payload_routes() {
        use axum::Router;
        use axum::body::Body;
        use axum::routing::{get, post};
        use std::fmt;
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        #[derive(Default)]
        struct Collector(Vec<(String, String)>);

        impl Visit for Collector {
            fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                self.0
                    .push((field.name().to_string(), format!("{value:?}")));
            }

            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.push((field.name().to_string(), value.to_string()));
            }
        }

        #[derive(Default)]
        struct Captured {
            spans: Vec<Vec<(String, String)>>,
            events: Vec<Vec<(String, String)>>,
        }

        struct CaptureSub(Arc<Mutex<Captured>>);

        impl Subscriber for CaptureSub {
            fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, span: &Attributes<'_>) -> Id {
                let mut c = Collector::default();
                span.record(&mut c);
                self.0.lock().expect("lock").spans.push(c.0);
                Id::from_u64(1)
            }
            fn record(&self, _span: &Id, _values: &Record<'_>) {}
            fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut c = Collector::default();
                event.record(&mut c);
                self.0.lock().expect("lock").events.push(c.0);
            }
            fn enter(&self, _span: &Id) {}
            fn exit(&self, _span: &Id) {}
        }

        let captured = Arc::new(Mutex::new(Captured::default()));
        let _guard = tracing::subscriber::set_default(CaptureSub(Arc::clone(&captured)));

        let app = Router::new()
            .route(
                "/v1/files/{token}",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                "/api/v1/mgmt/stats/calls/payload/step-up",
                post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .layer(http_trace_layer());

        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/files/secret-tok-999.pdf?foo=bar")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(r1.status(), StatusCode::INTERNAL_SERVER_ERROR);

        {
            let guard = captured.lock().expect("lock");
            let dbg = format!("{:?} {:?}", guard.spans, guard.events);
            assert!(!dbg.contains("secret-tok-999"), "leaked token: {dbg}");
            assert!(!dbg.contains("foo=bar"), "leaked query: {dbg}");
            assert!(dbg.contains(REDACTED_FILE_PATH), "missing redacted path");
        }

        captured.lock().expect("lock").spans.clear();
        captured.lock().expect("lock").events.clear();

        let r2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mgmt/stats/calls/payload/step-up")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(r2.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let guard = captured.lock().expect("lock");
        assert!(
            guard.spans.is_empty(),
            "silent path must not create trace spans: {:?}",
            guard.spans
        );
        assert!(
            guard.events.is_empty(),
            "silent path must not emit trace_layer events: {:?}",
            guard.events
        );
    }
}
