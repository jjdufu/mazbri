use super::post_commit::encrypt_stage;
use super::{HandlerCtx, IdempotencyStage, build_response};
use crate::crypto::TenantCryptoProfile;
use crate::gateway::idempotency::{IdempotencyCheckOutcome, ReplayedIdempotencyResponse};
use crate::gateway::metrics::classify_error_class;
use crate::gateway::rejection_log::AccessLogged;
use crate::gateway::response::ProxyError;
use crate::gateway::serializer::SerializedProxyResponse;
use crate::gateway::state::GatewayRequestTiming;
use crate::ratelimit::TransferRecord;
use axum::{
    http::{HeaderMap, StatusCode},
    response::Response,
};
use mazbri_core::{
    AccessBillingFields, AccessHttpFields, AccessLogEvent, AccessNetworkFields,
    AccessOutcomeFields, AccessRouteFields, AccessTimingFields, TraceContext, classify_outcome,
    emit_access_log,
};
use tracing::Instrument as _;
use uuid::Uuid;

pub(super) async fn settle_idempotency_guard(
    idem_guard: Option<super::super::idempotency::IdempotencyInFlightGuard>,
    status: u16,
    serialized: &SerializedProxyResponse,
    from_cbpro_fallback: bool,
    encryption_mode: &str,
) -> Option<Uuid> {
    let mut guard = idem_guard?;
    let epoch_id = guard.epoch_id();
    if (200..300).contains(&status) && serialized.success && !from_cbpro_fallback {
        guard.complete(serialized, encryption_mode).await;
    } else {
        guard.release_now().await;
    }
    Some(epoch_id)
}

pub(super) struct ReplayResponseArgs<'a> {
    pub(super) tenant_uuid: Uuid,
    pub(super) crypto_profile: &'a TenantCryptoProfile,
    pub(super) replayed: &'a ReplayedIdempotencyResponse,
    pub(super) http_path: &'a str,
    pub(super) timing: &'a GatewayRequestTiming,
    pub(super) headers: &'a HeaderMap,
    pub(super) source_ip: &'a str,
    pub(super) user_agent: &'a str,
    pub(super) trace_context: &'a TraceContext,
    pub(super) request_size: u64,
}

pub(super) async fn build_idempotency_replay_response(
    ctx: &HandlerCtx<'_>,
    args: ReplayResponseArgs<'_>,
) -> Result<Response, ProxyError> {
    let serialized = &args.replayed.serialized;
    if let Some(prepaid) = args.timing.bandwidth_prepaid {
        ctx.state
            .proxy_state
            .local_ratelimiter
            .record_transfer(&TransferRecord {
                tenant_id: args.tenant_uuid,
                bytes_in: args.request_size,
                bytes_out: serialized.response_bytes,
                prepaid_request_bytes: prepaid.prepaid_request_bytes,
                bandwidth_enabled: prepaid.bandwidth_enabled,
            });
    }
    let encrypted_response = encrypt_stage(
        ctx,
        args.tenant_uuid,
        args.crypto_profile,
        serialized,
        args.http_path,
    )
    .await?;
    emit_replay_access_log(ctx, &args);
    let http_status = StatusCode::from_u16(serialized.status).unwrap_or(StatusCode::OK);
    let mut response = build_response(http_status, encrypted_response, serialized.bytes.clone())?;
    response.extensions_mut().insert(AccessLogged);
    Ok(response)
}

pub(super) fn compute_replay_timing(
    elapsed_us: u64,
    raw_client_body_read_us: u64,
) -> (u64, u64) {
    let client_body_read_us = raw_client_body_read_us.min(elapsed_us);
    let internal_us = elapsed_us.saturating_sub(client_body_read_us);
    (client_body_read_us, internal_us)
}

pub(super) fn emit_replay_access_log(ctx: &HandlerCtx<'_>, args: &ReplayResponseArgs<'_>) {
    let serialized = &args.replayed.serialized;
    let elapsed_us = mazbri_core::num::micros_u64(args.timing.started_at.elapsed());
    let (client_body_read_us, internal_us) =
        compute_replay_timing(elapsed_us, args.timing.client_body_read_us);
    mazbri_core::trace_spans::set_span_attr(
        &tracing::Span::current(),
        "client_body_read_us",
        i64::try_from(client_body_read_us).unwrap_or(i64::MAX),
    );
    let dependency_wait_us = args.timing.dependency_wait_us();
    let header_str = |name: &str| {
        args.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    };
    let outcome = classify_outcome("", "", serialized.status);
    let event = AccessLogEvent::builder(ctx.state.proxy_state.service_name.as_ref().to_string())
        .trace_context(args.trace_context)
        .route(AccessRouteFields {
            tenant_id: Some(ctx.claims.tenant_id.clone()),
            tenant_code: Some(ctx.claims.tenant_code.clone()),
            product_id: Some(ctx.req.product_id.clone()),
            api_key_id: Some(ctx.claims.api_key_id.clone()).filter(|id| !id.is_empty()),
            ..AccessRouteFields::default()
        })
        .http(AccessHttpFields {
            method: ctx.req.method.clone(),
            protocol: "HTTP/2".to_string(),
            host_header: header_str("host"),
            path: ctx.req.path.clone(),
            route_template: ctx.req.path.clone(),
            status_code: serialized.status,
            request_bytes: args.request_size,
            response_bytes: serialized.response_bytes,
            user_agent: Some(args.user_agent.to_string()),
        })
        .timing(AccessTimingFields {
            duration_us: elapsed_us,
            upstream_service_time_us: Some(0),
            dependency_wait_us,
            internal_us,
            post_response_us: 0,
        })
        .billing(AccessBillingFields {
            event_id: args.replayed.epoch_id.to_string(),
            billable: false,
            price: String::new(),
            billing_code: 0,
            cost: "0".to_string(),
        })
        .network(AccessNetworkFields {
            upstream_status_code: Some(0),
            client_ip: Some(args.source_ip.to_string()),
            xff: header_str("x-forwarded-for"),
            cache_hit: true,
            fallback_used: false,
            retry_reasons: super::super::retry_ledger::current_retry_reasons(),
            ..AccessNetworkFields::default()
        })
        .outcome(AccessOutcomeFields {
            error_code: String::new(),
            error_stage: String::new(),
            response_flags: outcome.response_flags.to_string(),
            error_source: outcome.error_source.as_str().to_string(),
            error_class: classify_error_class(serialized.status, serialized.success, ""),
        })
        .build();
    emit_access_log("gateway.access", &event);
}

pub(super) async fn idempotency_stage(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
) -> Result<IdempotencyStage, ProxyError> {
    let (request_id, claims, req) = (ctx.request_id, ctx.claims, ctx.req);
    let Some(fingerprint) = req
        .fingerprint
        .as_deref()
        .filter(|fp| !fp.trim().is_empty())
    else {
        return Ok(IdempotencyStage::Proceed(None));
    };
    let idem_span = tracing::info_span!(
        "idempotency",
        request_id = %request_id,
        product_id = %req.product_id,
        tenant_code = %claims.tenant_code,
    );
    let outcome = match ctx
        .state
        .proxy_state
        .idempotency
        .check_or_acquire(tenant_uuid, req, fingerprint, request_id)
        .instrument(idem_span.clone())
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            super::super::stage_log::mark_stage_span_failed(&idem_span, "idempotency");
            return Err(err);
        }
    };
    drop(idem_span);
    match outcome {
        IdempotencyCheckOutcome::Replay(replayed) => Ok(IdempotencyStage::Replay(replayed)),
        IdempotencyCheckOutcome::Acquired(guard) => Ok(IdempotencyStage::Proceed(Some(guard))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_timing_deducts_client_body_read_us_and_preserves_identity() {
        let (read_us, internal_us) = compute_replay_timing(65_000, 52_000);
        assert_eq!(read_us, 52_000);
        assert_eq!(internal_us, 13_000);
        assert_eq!(read_us + internal_us, 65_000);

        // Guard against clock skew / clamping when client_body_read_us > elapsed_us.
        let (clamped_read_us, clamped_internal_us) = compute_replay_timing(40_000, 52_000);
        assert_eq!(clamped_read_us, 40_000);
        assert_eq!(clamped_internal_us, 0);
    }
}
