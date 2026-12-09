use super::handler::PRODUCT_ACCESS_DENIED;
use super::metrics::BALANCE_PRECHECK_TOTAL;
use super::post_response::build_billing_calculator;
use super::response::{ProxyError, gateway_error_response};
use super::state::GatewayRequestTiming;
use crate::balance_cache::SharedBalancePrecheckCache;
use crate::router::AppState;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use mazbri_auth::TenantContext;
use mazbri_product::model::TenantProductDetail;
use mazbri_product::{ProductLookupError, ProductLookupOutcome, ProductLookupSource};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::time::Instant;
use tracing::{Instrument as _, warn};
use uuid::Uuid;

/// RAII guard for a single balance precheck reservation (`reserve(estimated)`).
///
/// If the request fails before `post_response` takes ownership (e.g. `409`, `422`, `502`,
/// `Replay`, or client disconnect), dropping this guard automatically releases `reserved`
/// back to L1/L2 without renewing L2's TTL.
pub(crate) struct BalanceReservationGuard {
    cache: Option<SharedBalancePrecheckCache>,
    tenant_id: Uuid,
    reserved: Decimal,
    committed: bool,
}

impl BalanceReservationGuard {
    #[must_use]
    pub(crate) const fn none(tenant_id: Uuid) -> Self {
        Self {
            cache: None,
            tenant_id,
            reserved: Decimal::ZERO,
            committed: true,
        }
    }

    #[must_use]
    pub(crate) fn reserved(
        cache: Option<SharedBalancePrecheckCache>,
        tenant_id: Uuid,
        reserved: Decimal,
    ) -> Self {
        let committed = cache.is_none() || reserved <= Decimal::ZERO;
        Self {
            cache,
            tenant_id,
            reserved,
            committed,
        }
    }

    pub(crate) fn release_now(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        if let Some(ref cache) = self.cache {
            cache.release(self.tenant_id, self.reserved);
        }
        self.reserved = Decimal::ZERO;
    }

    /// Transfers ownership of `reserved` to `post_response` (`settle` / `release`), defusing Drop.
    #[must_use]
    pub(crate) fn take_reserved(&mut self) -> Decimal {
        self.committed = true;
        std::mem::replace(&mut self.reserved, Decimal::ZERO)
    }
}

impl Drop for BalanceReservationGuard {
    fn drop(&mut self) {
        if self.committed || self.reserved <= Decimal::ZERO {
            return;
        }
        self.committed = true;
        if let Some(ref cache) = self.cache {
            cache.release(self.tenant_id, self.reserved);
        }
    }
}

/// Carried in Axum request extensions when `balance_check_middleware` already resolved
/// `TenantProductDetail` and reserved `estimated_cost` for a plaintext request.
#[derive(Clone)]
pub struct PrecheckedProductGate {
    pub(crate) detail: TenantProductDetail,
    guard: Arc<Mutex<Option<BalanceReservationGuard>>>,
}

impl PrecheckedProductGate {
    fn new(detail: TenantProductDetail, guard: BalanceReservationGuard) -> Self {
        Self {
            detail,
            guard: Arc::new(Mutex::new(Some(guard))),
        }
    }

    #[must_use]
    pub(crate) fn take_guard(&self, tenant_id: Uuid) -> BalanceReservationGuard {
        self.guard
            .lock()
            .take()
            .unwrap_or_else(|| BalanceReservationGuard::none(tenant_id))
    }
}

/// Why the balance precheck refused a request; every variant renders a business error code.
#[derive(Debug)]
pub enum BalanceRejection {
    /// Unknown/denied product (403 E4030), unavailable billing (503) or internal failure.
    Proxy(ProxyError),
    /// Available balance below the estimated cost (402 E4020).
    Insufficient,
}

impl From<ProxyError> for BalanceRejection {
    fn from(error: ProxyError) -> Self {
        Self::Proxy(error)
    }
}

impl IntoResponse for BalanceRejection {
    fn into_response(self) -> Response {
        match self {
            Self::Proxy(error) => error.into_response(),
            Self::Insufficient => gateway_error_response(
                StatusCode::PAYMENT_REQUIRED,
                "E4020",
                "Insufficient balance",
                None,
            ),
        }
    }
}

async fn skip_check(
    next: Next,
    mut request: Request,
    mut timing: GatewayRequestTiming,
    stage_start: Instant,
) -> Response {
    timing.balance_check_us = mazbri_core::num::micros_u64(stage_start.elapsed());
    request.extensions_mut().insert(timing);
    next.run(request).await
}

fn reject_insufficient(
    bal_span: &tracing::Span,
    tenant_id: Uuid,
    product_id: &str,
    estimated_cost: Decimal,
    cache_source: &'static str,
) {
    BALANCE_PRECHECK_TOTAL
        .with_label_values(&[cache_source, "insufficient"])
        .inc();
    warn!(
        tenant_id = %tenant_id,
        product_id = %product_id,
        estimated_cost = %estimated_cost,
        "Balance check rejected request due to insufficient balance"
    );
    super::stage_log::mark_stage_span_failed_with_code(
        bal_span,
        "balance_check",
        "INSUFFICIENT_BALANCE",
    );
}

fn log_infra_failure(
    bal_span: &tracing::Span,
    tenant_id: Uuid,
    product_id: &str,
    error: &str,
    fail_open: bool,
) {
    let cache_source = "l3";
    BALANCE_PRECHECK_TOTAL
        .with_label_values(&[cache_source, "error"])
        .inc();
    warn!(
        tenant_id = %tenant_id,
        product_id = %product_id,
        error = %error,
        fail_open,
        "Balance check infra failure (timeout/pool/billing)"
    );
    super::stage_log::mark_stage_span_failed_with_code(
        bal_span,
        "balance_check",
        "SERVICE_UNAVAILABLE",
    );
}

fn estimate_cost(product_detail: &TenantProductDetail) -> Result<Decimal, BalanceRejection> {
    build_billing_calculator(Some(product_detail))
        .map(|calc| calc.calculate_call().amount)
        .map_err(|err| ProxyError::InternalError(err).into())
}

pub(crate) fn map_product_lookup_error(error: &ProductLookupError) -> ProxyError {
    match error {
        ProductLookupError::Timeout { .. } | ProductLookupError::Unavailable { .. } => {
            ProxyError::ServiceUnavailable(
                "product configuration temporarily unavailable".to_string(),
            )
        }
        ProductLookupError::InvalidData { .. } => {
            ProxyError::InternalError("invalid tenant product configuration".to_string())
        }
    }
}

async fn lookup_product_detail(
    state: &AppState,
    tenant_id: Uuid,
    product_id: &str,
    request_id: &str,
    tenant_code: &str,
    timing: &mut GatewayRequestTiming,
) -> Result<TenantProductDetail, BalanceRejection> {
    let started_at = Instant::now();
    let result = state
        .proxy_state
        .product_service
        .get_tenant_product_config_with_source(tenant_id, product_id)
        .await;
    let elapsed = started_at.elapsed();
    timing.product_detail_lookup_us = mazbri_core::num::micros_u64(elapsed);

    match result {
        Ok(ProductLookupOutcome {
            detail: Some(detail),
            source,
        }) => {
            if source == ProductLookupSource::ColdFetched {
                super::stage_log::stage_span("product_detail_lookup", elapsed)
                    .product(product_id)
                    .tenant(tenant_code)
                    .request_id(request_id)
                    .record();
            }
            Ok(detail)
        }
        Ok(ProductLookupOutcome { detail: None, .. }) => {
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                "Balance check rejected request because the tenant has no such product"
            );
            let err = ProxyError::Forbidden(PRODUCT_ACCESS_DENIED.to_string());
            super::stage_log::stage_span("product_detail_lookup", elapsed)
                .product(product_id)
                .tenant(tenant_code)
                .request_id(request_id)
                .error_code(err.error_code())
                .failed()
                .record();
            Err(err.into())
        }
        Err(error) => {
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %error,
                "Balance check failed because tenant product pricing lookup errored"
            );
            let err = map_product_lookup_error(&error);
            super::stage_log::stage_span("product_detail_lookup", elapsed)
                .product(product_id)
                .tenant(tenant_code)
                .request_id(request_id)
                .error_code(err.error_code())
                .failed()
                .record();
            Err(err.into())
        }
    }
}

/// L1/L2 原子比较扣减 → L3 单飞回源重试的余额预检（带硬超时）；
/// 返回 `(是否放行, 来源, 是否已在缓存中原子预占)`。
async fn check_and_reserve_balance(
    state: &AppState,
    billing_state: &mazbri_billing::BillingMiddlewareState,
    tenant_id: Uuid,
    required: Decimal,
    estimated_cost: Decimal,
    timeout_ms: u64,
) -> Result<(bool, &'static str, bool), String> {
    let check_fut = async {
        if let Some(cache) = state.balance_cache.as_ref() {
            // Fast path: atomic L1 compare-and-reserve (`fetch_update` CAS).
            if let Some(reserved) = cache.try_reserve_l1(tenant_id, required, estimated_cost) {
                if reserved {
                    return Ok::<(bool, &'static str, bool), String>((true, "l1", true));
                }
                if cache.should_recheck_l3(tenant_id) {
                    let billing_service = std::sync::Arc::clone(&billing_state.billing_service);
                    cache.trigger_l3_recheck_background(tenant_id, move || async move {
                        billing_service
                            .get_balance(tenant_id)
                            .await
                            .map(|b| b.available)
                            .map_err(|e| e.to_string())
                    });
                }
                return Ok((false, "l1", false));
            }

            // L1 miss: per-tenant singleflight L2 Hash lookup -> atomic L1 CAS.
            if cache.load_l2_into_l1_singleflight(tenant_id).await
                && let Some(reserved) = cache.try_reserve_l1(tenant_id, required, estimated_cost)
            {
                if reserved {
                    return Ok((true, "l2", true));
                }
                if cache.should_recheck_l3(tenant_id) {
                    let billing_service = std::sync::Arc::clone(&billing_state.billing_service);
                    cache.trigger_l3_recheck_background(tenant_id, move || async move {
                        billing_service
                            .get_balance(tenant_id)
                            .await
                            .map(|b| b.available)
                            .map_err(|e| e.to_string())
                    });
                }
                return Ok((false, "l2", false));
            }

            // Cold L1+L2 miss: detached singleflight L3 refresh -> atomic CAS once.
            let billing_service = std::sync::Arc::clone(&billing_state.billing_service);
            let available = cache
                .fetch_l3_singleflight(tenant_id, move || async move {
                    billing_service
                        .get_balance(tenant_id)
                        .await
                        .map(|b| b.available)
                        .map_err(|e| e.to_string())
                })
                .await?;
            if let Some(ok) = cache.try_reserve_l1(tenant_id, required, estimated_cost) {
                return Ok((ok, "l3", ok));
            }
            if available >= required {
                cache.reserve(tenant_id, estimated_cost);
                Ok((true, "l3", true))
            } else {
                Ok((false, "l3", false))
            }
        } else {
            billing_state
                .billing_service
                .check_balance(tenant_id, estimated_cost)
                .await
                .map(|v| (v, "l3", false))
                .map_err(|error| error.to_string())
        }
    };
    match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), check_fut).await {
        Ok(inner) => inner,
        Err(_) => Err(format!("balance check timed out after {timeout_ms}ms")),
    }
}

/// Shared product authorization + balance precheck + single reservation gate, invoked in
/// `balance_check_middleware` for plaintext requests and post-decrypt in `handler.rs` for encrypted requests.
pub(crate) async fn enforce_product_and_balance_gate(
    state: &AppState,
    tenant_id: Uuid,
    product_id: &str,
    request_id: &str,
    tenant_code: &str,
    timing: &mut GatewayRequestTiming,
) -> Result<(TenantProductDetail, BalanceReservationGuard), BalanceRejection> {
    let product_detail = lookup_product_detail(
        state,
        tenant_id,
        product_id,
        request_id,
        tenant_code,
        timing,
    )
    .await?;

    let Some(billing_state) = state.billing_state.as_ref() else {
        timing.balance_check_us = 0;
        return Ok((product_detail, BalanceReservationGuard::none(tenant_id)));
    };

    let bal_span = tracing::info_span!(
        "balance_check",
        request_id = %request_id,
        product_id = %product_id,
        tenant_code = %tenant_code,
    );
    enforce_balance_gate_inner(
        &bal_span,
        state,
        billing_state,
        tenant_id,
        product_id,
        product_detail,
        timing,
    )
    .instrument(bal_span.clone())
    .await
}

async fn enforce_balance_gate_inner(
    bal_span: &tracing::Span,
    state: &AppState,
    billing_state: &mazbri_billing::BillingMiddlewareState,
    tenant_id: Uuid,
    product_id: &str,
    product_detail: TenantProductDetail,
    timing: &mut GatewayRequestTiming,
) -> Result<(TenantProductDetail, BalanceReservationGuard), BalanceRejection> {
    let balance_stage_start = Instant::now();
    let estimated_cost = estimate_cost(&product_detail)?;
    let required = crate::balance_cache::required_available(estimated_cost);
    let timeout_ms = state.balance_check_timeout_ms.max(50);
    let fail_open = matches!(
        state.balance_check_failure_mode,
        crate::router::BalanceFailureMode::FailOpen
    );

    let decision = check_and_reserve_balance(
        state,
        billing_state,
        tenant_id,
        required,
        estimated_cost,
        timeout_ms,
    )
    .await;
    timing.balance_check_us = mazbri_core::num::micros_u64(balance_stage_start.elapsed());

    match decision {
        Ok((true, cache_source, reserved_in_cache)) => {
            BALANCE_PRECHECK_TOTAL
                .with_label_values(&[cache_source, "allowed"])
                .inc();
            let guard = if reserved_in_cache {
                BalanceReservationGuard::reserved(
                    state.balance_cache.clone(),
                    tenant_id,
                    estimated_cost,
                )
            } else {
                BalanceReservationGuard::none(tenant_id)
            };
            Ok((product_detail, guard))
        }
        Ok((false, cache_source, _)) => {
            reject_insufficient(
                bal_span,
                tenant_id,
                product_id,
                estimated_cost,
                cache_source,
            );
            Err(BalanceRejection::Insufficient)
        }
        Err(error) => {
            log_infra_failure(bal_span, tenant_id, product_id, &error, fail_open);
            if fail_open {
                BALANCE_PRECHECK_TOTAL
                    .with_label_values(&["l3", "fail_open"])
                    .inc();
                Ok((product_detail, BalanceReservationGuard::none(tenant_id)))
            } else {
                Err(ProxyError::ServiceUnavailable("balance check unavailable".to_string()).into())
            }
        }
    }
}

/// # Errors
///
/// 余额不足、产品无权限或预检不可用时返回拒绝响应。
pub async fn balance_check_middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, BalanceRejection> {
    let stage_start = Instant::now();
    let mut timing = request
        .extensions()
        .get::<GatewayRequestTiming>()
        .cloned()
        .unwrap_or_else(|| GatewayRequestTiming::new(stage_start));
    if !state.balance_check_enabled || state.billing_state.is_none() {
        return Ok(skip_check(next, request, timing, stage_start).await);
    }
    let Some(tenant_context) = request.extensions().get::<TenantContext>().cloned() else {
        warn!("Skipping balance check because tenant context was not present on the request");
        return Err(ProxyError::InternalError("tenant context missing".to_string()).into());
    };
    let Some(product_id) = tenant_context.product_id.clone() else {
        // Encrypted request: inner `product_id` is hidden inside ciphertext envelope here;
        // Stage-2 post-decrypt gate in `unified_gateway_handler` will enforce product + balance check!
        return Ok(skip_check(next, request, timing, stage_start).await);
    };
    let request_id =
        mazbri_core::current_request_trace().map_or_default(|trace| trace.request_id.to_string());
    let tenant_code = request
        .extensions()
        .get::<crate::auth::claims::MazbriClaims>()
        .map_or("", |claims| claims.tenant_code.as_str())
        .to_string();
    let rejection_slot = request
        .extensions()
        .get::<super::rejection_log::RejectionSlot>()
        .cloned();
    let (product_detail, guard) = match enforce_product_and_balance_gate(
        &state,
        tenant_context.tenant_id,
        &product_id,
        &request_id,
        &tenant_code,
        &mut timing,
    )
    .await
    {
        Ok(pair) => pair,
        Err(rejection) => {
            if let Some(slot) = rejection_slot {
                slot.set_dependency_wait_us(timing.dependency_wait_us());
            }
            return Err(rejection);
        }
    };
    request
        .extensions_mut()
        .insert(PrecheckedProductGate::new(product_detail.clone(), guard));
    request.extensions_mut().insert(product_detail);
    request.extensions_mut().insert(timing);
    Ok(next.run(request).await)
}

#[cfg(test)]
mod rejection_tests {
    use super::*;
    use crate::gateway::response::GatewayErrorCode;

    fn code(response: &Response) -> Option<&str> {
        response
            .extensions()
            .get::<GatewayErrorCode>()
            .map(|c| c.0.as_str())
    }

    #[test]
    fn unknown_product_is_403_e4030() {
        let response =
            BalanceRejection::from(ProxyError::Forbidden(PRODUCT_ACCESS_DENIED.to_string()))
                .into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(code(&response), Some("E4030"));
    }

    #[test]
    fn insufficient_balance_is_402_e4020() {
        let response = BalanceRejection::Insufficient.into_response();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        assert_eq!(code(&response), Some("E4020"));
    }

    #[tokio::test]
    async fn t3_1_product_lookup_errors_map_to_sanitized_503_and_500() {
        for err in [
            ProductLookupError::Timeout {
                cause: "sqlx pool timed out at 10.0.0.1".to_string(),
            },
            ProductLookupError::Unavailable {
                cause: "sqlx connection refused 192.168.50.51".to_string(),
            },
        ] {
            let proxy_err = map_product_lookup_error(&err);
            let resp = BalanceRejection::from(proxy_err).into_response();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(code(&resp), Some("E5030"));
            let body = axum::body::to_bytes(resp.into_body(), 8192)
                .await
                .expect("read body");
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("sqlx"));
            assert!(!text.contains("10.0.0.1"));
            assert!(!text.contains("192.168"));
        }

        let invalid = ProductLookupError::InvalidData {
            cause: "bad unit_price 'neg-999' in sqlx row".to_string(),
        };
        let resp = BalanceRejection::from(map_product_lookup_error(&invalid)).into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code(&resp), Some("E5000"));
        let body = axum::body::to_bytes(resp.into_body(), 8192)
            .await
            .expect("read body");
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("sqlx"));
        assert!(!text.contains("neg-999"));
    }
}
