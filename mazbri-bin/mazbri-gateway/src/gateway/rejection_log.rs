//! Access log for requests the gateway rejects before (or instead of) the full proxy path.
//!
//! Auth failures, unknown/denied products, rate limits, insufficient balance and handler
//! errors never reach `finish_request`, so they used to leave no `gateway.access` line and
//! therefore no `request_logs` row. This outermost route layer emits one for every error
//! response the handler did not already log, carrying status, business error code and the
//! request's trace context.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use mazbri_core::{
    AccessBillingFields, AccessPayloadFields, AccessTimingFields, OutcomeClass, TraceContext,
    classify_outcome,
};

use super::access_log::{GatewayAccessLogSnapshot, SnapshotStr};
use super::metrics::classify_error_class;
use super::response::{GatewayErrorCode, GatewayOutcome, status_error_code};
use super::retry_ledger::scope_retry_ledger;

/// Response extension: the handler already emitted the full `gateway.access` line.
#[derive(Debug, Clone, Copy)]
pub struct AccessLogged;

/// What earlier layers learned about the caller, for the rejection log.
#[derive(Debug, Clone, Default)]
pub struct RejectionScope {
    pub tenant_id: Option<Arc<str>>,
    pub tenant_code: Option<Arc<str>>,
    pub api_key_id: Option<Arc<str>>,
    pub product_id: Option<Arc<str>>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub request_bytes: Option<u64>,
    pub dependency_wait_us: u64,
    pub client_body_read_us: u64,
}

/// Shared slot inserted into request extensions; the auth layer fills it once the caller
/// and payload are known, and this layer reads it after the inner stack returns.
#[derive(Debug, Clone, Default)]
pub struct RejectionSlot(Arc<Mutex<RejectionScope>>);

impl RejectionSlot {
    pub fn set(&self, mut scope: RejectionScope) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if scope.client_body_read_us == 0 {
            scope.client_body_read_us = guard.client_body_read_us;
        }
        *guard = scope;
    }

    pub fn update_inner_request(&self, product_id: Arc<str>, method: String, path: String) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.product_id = Some(product_id);
        guard.method = Some(method);
        guard.path = Some(path);
    }

    pub fn set_dependency_wait_us(&self, dependency_wait_us: u64) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dependency_wait_us = dependency_wait_us;
    }

    pub fn set_client_body_read_us(&self, client_body_read_us: u64) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .client_body_read_us = client_body_read_us;
    }

    #[cfg(test)]
    pub(crate) fn peek_client_body_read_us(&self) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .client_body_read_us
    }

    fn take(&self) -> RejectionScope {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Compute `(upstream_service_time_us, internal_us)` preserving
/// `duration_us == client_body_read_us.min(duration_us) + upstream_service_time_us + internal_us`.
#[must_use]
pub(crate) fn compute_rejection_timing(
    duration_us: u64,
    raw_wire_us: u64,
    raw_client_body_read_us: u64,
) -> (u64, u64, u64) {
    let client_body_read_us = raw_client_body_read_us.min(duration_us);
    let upstream_service_time_us = raw_wire_us.min(duration_us.saturating_sub(client_body_read_us));
    let internal_us = duration_us
        .saturating_sub(upstream_service_time_us)
        .saturating_sub(client_body_read_us);
    (client_body_read_us, upstream_service_time_us, internal_us)
}

/// Stage label for a rejection, from its status.
#[must_use]
pub fn rejection_stage(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "auth",
        402 => "balance",
        429 => "ratelimit",
        400..=499 => "request",
        _ => "gateway",
    }
}

/// Business error code of an error response: the code the response carries, else the
/// default for its status.
#[must_use]
pub fn rejection_error_code(response: &Response) -> String {
    response.extensions().get::<GatewayErrorCode>().map_or_else(
        || status_error_code(response.status()).0.to_string(),
        |code| code.0.clone(),
    )
}

pub async fn rejection_access_log_middleware(
    State(state): State<crate::router::AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let started_at = Instant::now();
    let trace_context = req
        .extensions()
        .get::<TraceContext>()
        .cloned()
        .unwrap_or_else(TraceContext::current);
    let headers = req.headers().clone();
    let peer_addr = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0);
    let client_ip = state.ip_extractor.extract_or_unknown(&headers, peer_addr);
    let http_path = req.uri().path().to_string();
    let slot = RejectionSlot::default();
    req.extensions_mut().insert(slot.clone());

    // 重试台账包住鉴权、限流与处理函数：成功访问行和下面的拒绝行读的是同一份。
    let (response, ledger) = scope_retry_ledger(next.run(req)).await;
    let status = response.status();
    if response.extensions().get::<AccessLogged>().is_some()
        || !(status.is_client_error() || status.is_server_error())
    {
        return response;
    }
    let scope = slot.take();
    let error_code = rejection_error_code(&response);
    let error_stage = rejection_stage(status);
    let outcome = response.extensions().get::<GatewayOutcome>().map_or_else(
        || classify_outcome(&error_code, error_stage, status.as_u16()),
        |o| o.0,
    );
    let duration_us = mazbri_core::num::micros_u64(started_at.elapsed());
    let (client_body_read_us, upstream_service_time_us, internal_us) = compute_rejection_timing(
        duration_us,
        ledger.upstream_wire_us(),
        scope.client_body_read_us,
    );
    if client_body_read_us >= super::state::LOCAL_SPAN_TIMING_MIN_US {
        mazbri_core::trace_spans::set_span_attr(
            &tracing::Span::current(),
            "client_body_read_us",
            i64::try_from(client_body_read_us).unwrap_or(i64::MAX),
        );
    }
    emit_rejection_log(
        &state.proxy_state,
        RejectionLog {
            trace_context,
            headers: &headers,
            client_ip,
            http_path,
            scope,
            status: status.as_u16(),
            error_code,
            error_stage,
            outcome,
            retry_reasons: ledger.reasons(),
            duration_us,
            upstream_service_time_us,
            internal_us,
        },
    );
    response
}

struct RejectionLog<'a> {
    trace_context: TraceContext,
    headers: &'a HeaderMap,
    client_ip: String,
    http_path: String,
    scope: RejectionScope,
    status: u16,
    error_code: String,
    error_stage: &'static str,
    outcome: OutcomeClass,
    retry_reasons: Vec<String>,
    duration_us: u64,
    upstream_service_time_us: u64,
    internal_us: u64,
}

fn emit_rejection_log(proxy_state: &super::ProxyState, log: RejectionLog<'_>) {
    let header_str = |name: &str| {
        log.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    };
    let RejectionScope {
        tenant_id,
        tenant_code,
        api_key_id,
        product_id,
        method,
        path: scope_path,
        request_bytes: scope_request_bytes,
        dependency_wait_us,
        ..
    } = log.scope;
    let path = scope_path.unwrap_or(log.http_path);
    let request_bytes = scope_request_bytes.unwrap_or_else(|| {
        header_str("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or_default()
    });
    let error_class = classify_error_class(log.status, false, &log.error_code);
    proxy_state.enqueue_access_log(GatewayAccessLogSnapshot {
        message: "gateway_rejected",
        service: Cow::Borrowed("mazbri-gateway"),
        trace_context: log.trace_context,
        tenant_id,
        tenant_code,
        product_id,
        supplier_id: None,
        supplier_code: None,
        channel_id: None,
        channel_code: None,
        attempt_order: None,
        api_key_id,
        method: method.unwrap_or_else(|| "POST".to_string()),
        host_header: header_str("host"),
        route_template: None,
        path,
        status_code: log.status,
        request_bytes,
        response_bytes: 0,
        user_agent: header_str("user-agent"),
        timing: AccessTimingFields {
            duration_us: log.duration_us,
            upstream_service_time_us: Some(log.upstream_service_time_us),
            dependency_wait_us,
            internal_us: log.internal_us,
            post_response_us: 0,
        },
        billing: AccessBillingFields::default(),
        upstream_url: None,
        live_upstream: false,
        upstream_status_code: None,
        client_ip: log.client_ip,
        xff: header_str("x-forwarded-for"),
        cache_hit: false,
        fallback_used: false,
        retry_reasons: log.retry_reasons,
        upstream_request_id: None,
        upstream_mode: SnapshotStr::Static(""),
        contract_id: SnapshotStr::Static(""),
        error_code: log.error_code,
        error_stage: Cow::Borrowed(log.error_stage),
        outcome: log.outcome,
        error_class,
        payload: AccessPayloadFields::default(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn error_code_prefers_response_extension() {
        let response = super::super::response::gateway_error_response(
            StatusCode::FORBIDDEN,
            "E4031",
            "x",
            None,
        );
        assert_eq!(rejection_error_code(&response), "E4031");
    }

    #[test]
    fn error_code_falls_back_to_status_default() {
        let response = StatusCode::PAYMENT_REQUIRED.into_response();
        assert_eq!(rejection_error_code(&response), "E4020");
        let response = StatusCode::UNAUTHORIZED.into_response();
        assert_eq!(rejection_error_code(&response), "E4010");
        let response = StatusCode::UNPROCESSABLE_ENTITY.into_response();
        assert_eq!(rejection_error_code(&response), "E4221");
    }

    #[test]
    fn stage_follows_status() {
        assert_eq!(rejection_stage(StatusCode::UNAUTHORIZED), "auth");
        assert_eq!(rejection_stage(StatusCode::PAYMENT_REQUIRED), "balance");
        assert_eq!(rejection_stage(StatusCode::TOO_MANY_REQUESTS), "ratelimit");
        assert_eq!(rejection_stage(StatusCode::FORBIDDEN), "request");
        assert_eq!(rejection_stage(StatusCode::SERVICE_UNAVAILABLE), "gateway");
    }

    #[test]
    fn slot_take_resets_scope() {
        let slot = RejectionSlot::default();
        slot.set(RejectionScope {
            tenant_code: Some("T".into()),
            ..RejectionScope::default()
        });
        slot.update_inner_request("8000000001".into(), "POST".into(), "/v1".into());
        slot.set_dependency_wait_us(4_321);
        let taken = slot.take();
        assert_eq!(taken.tenant_code.as_deref(), Some("T"));
        assert_eq!(taken.product_id.as_deref(), Some("8000000001"));
        assert_eq!(taken.dependency_wait_us, 4_321);
        assert!(slot.take().tenant_code.is_none());
    }

    #[tokio::test]
    async fn rejection_timing_attributes_ledger_wire_us_and_preserves_identity() {
        let ((), ledger) = scope_retry_ledger(async {
            super::super::retry_ledger::note_upstream_wire(std::time::Duration::from_micros(
                12_500,
            ));
        })
        .await;
        let duration_us = 15_000_u64;
        let (client_read_us, upstream_us, internal_us) =
            compute_rejection_timing(duration_us, ledger.upstream_wire_us(), 0);
        assert_eq!(client_read_us, 0);
        assert_eq!(upstream_us, 12_500);
        assert_eq!(internal_us, 2_500);
        assert_eq!(client_read_us + upstream_us + internal_us, duration_us);
    }

    #[test]
    fn slot_preserves_client_body_read_us_across_scope_overwrite_and_deducts_internal() {
        let slot = RejectionSlot::default();
        slot.set_client_body_read_us(52_000);
        // Subsequent full-scope overwrite with client_body_read_us = 0 must preserve recorded value.
        slot.set(RejectionScope {
            tenant_code: Some("T-SLOW".into()),
            request_bytes: Some(15_360),
            ..RejectionScope::default()
        });
        let taken = slot.take();
        assert_eq!(taken.tenant_code.as_deref(), Some("T-SLOW"));
        assert_eq!(taken.client_body_read_us, 52_000);

        let duration_us = 58_000_u64;
        let (read_us, wire_us, internal_us) =
            compute_rejection_timing(duration_us, 0, taken.client_body_read_us);
        assert_eq!(read_us, 52_000);
        assert_eq!(wire_us, 0);
        assert_eq!(internal_us, 6_000);
        assert_eq!(read_us + wire_us + internal_us, duration_us);
    }
}
