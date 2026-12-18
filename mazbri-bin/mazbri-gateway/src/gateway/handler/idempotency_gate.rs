use super::post_commit::encrypt_stage;
use super::{HandlerCtx, IdempotencyStage, build_response};
use crate::crypto::{CachedTenantCryptoProfile, CachedTenantKeyMaterial};
use crate::gateway::access_log::GatewayAccessLogSnapshot;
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
use mazbri_billing::ServedBy;
use mazbri_core::{
    AccessBillingFields, AccessPayloadFields, AccessTimingFields, TraceContext, classify_outcome,
};
use std::borrow::Cow;
use std::sync::Arc;
use tracing::Instrument as _;
use uuid::Uuid;

pub(super) struct SettleIdempotencyArgs<'a> {
    pub(super) idem_guard: Option<super::super::idempotency::IdempotencyInFlightGuard>,
    pub(super) status: u16,
    pub(super) serialized: &'a SerializedProxyResponse,
    pub(super) served_by: ServedBy,
    pub(super) encryption_mode: &'a str,
    pub(super) biz_fingerprint: String,
    pub(super) ttl_secs: usize,
}

pub(super) async fn settle_idempotency_guard(args: SettleIdempotencyArgs<'_>) -> Option<Uuid> {
    let mut guard = args.idem_guard?;
    let epoch_id = guard.epoch_id();
    if (200..300).contains(&args.status)
        && args.serialized.success
        && args.served_by != ServedBy::CbproFallback
    {
        guard
            .complete(
                args.serialized,
                args.encryption_mode,
                args.biz_fingerprint,
                args.served_by,
                args.ttl_secs,
            )
            .await;
    } else {
        guard.release_now().await;
    }
    Some(epoch_id)
}

pub(super) struct ReplayResponseArgs<'a> {
    pub(super) tenant_uuid: Uuid,
    pub(super) crypto_profile: &'a CachedTenantCryptoProfile,
    pub(super) tenant_key: Option<&'a Arc<CachedTenantKeyMaterial>>,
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
        args.tenant_key,
        serialized,
        args.http_path,
    )
    .await?;
    emit_replay_access_log(ctx, &args);
    let http_status = StatusCode::from_u16(serialized.status).unwrap_or(StatusCode::OK);
    let plain_bytes = if encrypted_response.is_some() {
        Vec::new()
    } else {
        serialized.bytes.clone()
    };
    let mut response = build_response(http_status, encrypted_response, plain_bytes)?;
    response.extensions_mut().insert(AccessLogged);
    Ok(response)
}

pub(super) fn compute_replay_timing(elapsed_us: u64, raw_client_body_read_us: u64) -> (u64, u64) {
    let client_body_read_us = raw_client_body_read_us.min(elapsed_us);
    let internal_us = elapsed_us.saturating_sub(client_body_read_us);
    (client_body_read_us, internal_us)
}

pub(super) fn emit_replay_access_log(ctx: &HandlerCtx<'_>, args: &ReplayResponseArgs<'_>) {
    let serialized = &args.replayed.serialized;
    let elapsed_us = mazbri_core::num::micros_u64(args.timing.started_at.elapsed());
    let (client_body_read_us, internal_us) =
        compute_replay_timing(elapsed_us, args.timing.client_body_read_us);
    if client_body_read_us >= crate::gateway::state::LOCAL_SPAN_TIMING_MIN_US {
        mazbri_core::trace_spans::set_span_attr(
            &tracing::Span::current(),
            "client_body_read_us",
            i64::try_from(client_body_read_us).unwrap_or(i64::MAX),
        );
    }
    let dependency_wait_us = args.timing.dependency_wait_us();
    let header_str = |name: &str| {
        args.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    };
    let outcome = classify_outcome("", "", serialized.status);
    let service = if ctx.state.proxy_state.service_name.as_ref() == "mazbri-gateway" {
        Cow::Borrowed("mazbri-gateway")
    } else {
        Cow::Owned(ctx.state.proxy_state.service_name.as_ref().to_string())
    };
    ctx.state
        .proxy_state
        .enqueue_access_log(GatewayAccessLogSnapshot {
            message: "request_completed",
            service,
            trace_context: args.trace_context.clone(),
            tenant_id: Some(Arc::clone(&ctx.claims.tenant_id)),
            tenant_code: Some(Arc::clone(&ctx.claims.tenant_code)),
            product_id: Some(Arc::clone(&ctx.req.product_id)),
            supplier_id: None,
            supplier_code: None,
            channel_id: None,
            channel_code: None,
            attempt_order: None,
            api_key_id: (!ctx.claims.api_key_id.is_empty())
                .then(|| Arc::clone(&ctx.claims.api_key_id)),
            method: ctx.req.method.clone(),
            host_header: header_str("host"),
            path: ctx.req.path.clone(),
            route_template: None,
            status_code: serialized.status,
            request_bytes: args.request_size,
            response_bytes: serialized.response_bytes,
            user_agent: (!args.user_agent.is_empty()).then(|| args.user_agent.to_string()),
            timing: AccessTimingFields {
                duration_us: elapsed_us,
                upstream_service_time_us: Some(0),
                dependency_wait_us,
                internal_us,
                post_response_us: 0,
            },
            billing: AccessBillingFields {
                event_id: args.replayed.epoch_id.to_string(),
                billable: false,
                price: String::new(),
                billing_code: 0,
                cost: "0".to_string(),
            },
            upstream_url: None,
            live_upstream: false,
            upstream_status_code: Some(0),
            client_ip: args.source_ip.to_string(),
            xff: header_str("x-forwarded-for"),
            cache_hit: true,
            fallback_used: false,
            retry_reasons: super::super::retry_ledger::current_retry_reasons(),
            upstream_request_id: None,
            upstream_mode: super::super::access_log::SnapshotStr::Static(""),
            contract_id: super::super::access_log::SnapshotStr::Static(""),
            error_code: String::new(),
            error_stage: Cow::Borrowed(""),
            outcome,
            error_class: classify_error_class(serialized.status, serialized.success, ""),
            payload: AccessPayloadFields {
                payload_key: Cow::Borrowed(""),
                biz_fingerprint: Cow::Owned(args.replayed.biz_fingerprint.clone()),
                request_body_sha256: Cow::Borrowed(""),
                response_body_sha256: Cow::Borrowed(""),
                payload_stored: false,
                served_by: Cow::Borrowed(args.replayed.served_by.as_str()),
            },
        });
}

pub(super) async fn idempotency_stage(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
) -> Result<IdempotencyStage, ProxyError> {
    let (request_id, req) = (ctx.request_id, ctx.req);
    let Some(fingerprint) = req
        .fingerprint
        .as_deref()
        .filter(|fp| !fp.trim().is_empty())
    else {
        return Ok(IdempotencyStage::Proceed(None));
    };
    let idem_span = tracing::info_span!("idempotency", product_id = %req.product_id);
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

    #[tokio::test]
    async fn emit_replay_access_log_leaves_payload_sha256_empty_and_unarchived() {
        let tenant_uuid = Uuid::now_v7();
        let tenant_str = tenant_uuid.to_string();
        let (log_tx, mut log_rx) = crate::gateway::access_log::test_capture_channel(4);
        let mut state = super::super::tests::build_test_app_state(None, None);
        state.proxy_state.access_log_tx = Some(log_tx);
        let claims = super::super::tests::sample_claims(&tenant_str);
        let req = super::super::tests::test_gateway_req();
        let crypto_profile = super::super::tests::test_crypto_profile(tenant_uuid);
        let headers = HeaderMap::new();
        let trace_context = TraceContext::current();
        let timing = GatewayRequestTiming::new(std::time::Instant::now());
        let replayed = ReplayedIdempotencyResponse {
            epoch_id: Uuid::now_v7(),
            serialized: SerializedProxyResponse {
                status: 200,
                success: true,
                response_bytes: 24,
                content_type: Some("application/json".to_string()),
                bytes: br#"{"success":true,"data":{}}"#.to_vec(),
            },
            biz_fingerprint: "c".repeat(64),
            served_by: ServedBy::Upstream,
        };
        let ctx = HandlerCtx {
            state: &state,
            claims: &claims,
            req: &req,
            request_id: "req-replay-1",
        };
        let args = ReplayResponseArgs {
            tenant_uuid,
            crypto_profile: &crypto_profile,
            tenant_key: None,
            replayed: &replayed,
            http_path: "/api/v1/gateway",
            timing: &timing,
            headers: &headers,
            source_ip: "127.0.0.1",
            user_agent: "test",
            trace_context: &trace_context,
            request_size: 16,
        };

        emit_replay_access_log(&ctx, &args);

        let snap = log_rx.try_recv().expect("captured replay access log");
        assert!(!snap.payload.payload_stored);
        assert_eq!(snap.payload.payload_key.as_ref(), "");
        assert_eq!(snap.payload.request_body_sha256.as_ref(), "");
        assert_eq!(snap.payload.response_body_sha256.as_ref(), "");
        assert_eq!(snap.payload.biz_fingerprint.as_ref(), "c".repeat(64));
    }
}
