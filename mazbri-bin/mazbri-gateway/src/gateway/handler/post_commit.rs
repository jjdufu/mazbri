use super::{CompletedRequest, FetchedResponse, HandlerCtx};
use crate::crypto::{CachedTenantCryptoProfile, CachedTenantKeyMaterial};
use crate::gateway::access_log::{GatewayAccessLogSnapshot, SnapshotStr};
use crate::gateway::execution::UpstreamResponse;
use crate::gateway::metrics::{
    API_PROXY_DURATION_SECONDS, GATEWAY_PLATFORM_LOCAL_SECONDS, GATEWAY_UPSTREAM_WAIT_SECONDS,
    classify_error_class,
};
use crate::gateway::post_response::{
    PostResponseTaskArgs, UsageChargeContext, is_callback_known_absent, spawn_post_response_tasks,
};
use crate::gateway::response::ProxyError;
use crate::gateway::serializer::{SerializedProxyResponse, serialize_proxy_response};
use crate::gateway::state::GatewayRequestTiming;
use crate::gateway::validation::GatewayRequest;
use crate::ratelimit::TransferRecord;
use mazbri_billing::ServedBy;
use mazbri_core::crypto::transport::TransportEnvelope;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::{AccessBillingFields, AccessPayloadFields, AccessTimingFields, classify_outcome};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{Instrument as _, warn};
use uuid::Uuid;

pub(super) fn serialize_stage(
    ctx: &HandlerCtx<'_>,
    response: &UpstreamResponse,
    response_error: Option<&str>,
) -> Result<SerializedProxyResponse, ProxyError> {
    let (request_id, req) = (ctx.request_id, ctx.req);
    match serialize_proxy_response(
        response.status,
        request_id,
        &response.body,
        response_error,
        response.content_type.as_deref(),
    ) {
        Ok(s) => Ok(s),
        Err(err) => {
            let ser_span = tracing::info_span!("response_serialize", product_id = %req.product_id);
            let _entered = ser_span.enter();
            super::super::stage_log::mark_stage_span_failed(&ser_span, "response_serialize");
            Err(err)
        }
    }
}

pub(super) fn record_bandwidth(
    ctx: &HandlerCtx<'_>,
    timing: &GatewayRequestTiming,
    tenant_uuid: Uuid,
    request_size: u64,
    serialized: &SerializedProxyResponse,
    fetched: &FetchedResponse,
) {
    let Some(prepaid) = timing.bandwidth_prepaid else {
        return;
    };
    let bytes_out = serialized
        .response_bytes
        .max(fetched.response.body_bytes_len);
    ctx.state
        .proxy_state
        .local_ratelimiter
        .record_transfer(&TransferRecord {
            tenant_id: tenant_uuid,
            bytes_in: request_size,
            bytes_out,
            prepaid_request_bytes: prepaid.prepaid_request_bytes,
            bandwidth_enabled: prepaid.bandwidth_enabled,
        });
}

pub(super) async fn encrypt_stage(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    crypto_profile: &CachedTenantCryptoProfile,
    tenant_key: Option<&Arc<CachedTenantKeyMaterial>>,
    serialized: &SerializedProxyResponse,
    http_path: &str,
) -> Result<Option<TransportEnvelope>, ProxyError> {
    if crypto_profile.encryption_mode() != "full" {
        return Ok(None);
    }
    let req = ctx.req;
    let enc_span = tracing::info_span!("response_encrypt", product_id = %req.product_id);
    let encrypted = match ctx
        .state
        .proxy_state
        .crypto_state
        .encrypt_response_bytes(
            tenant_uuid,
            crypto_profile,
            tenant_key,
            &serialized.bytes,
            http_path,
        )
        .instrument(enc_span.clone())
        .await
    {
        Ok(enc) => enc,
        Err(err) => {
            super::super::stage_log::mark_stage_span_failed(&enc_span, "response_encrypt");
            return Err(err);
        }
    };
    drop(enc_span);
    Ok(Some(encrypted))
}

pub(super) fn finish_request(ctx: &HandlerCtx<'_>, done: &mut CompletedRequest<'_>) {
    let req = ctx.req;
    let fetched = done.fetched;
    let service_total_ms = i32::saturating_from(done.timing.started_at.elapsed().as_millis());
    let billing_enqueue_started = Instant::now();
    let (usage_event, usage_event_produced, billing_fields) =
        prepare_usage_event(ctx, done, service_total_ms);
    done.timing.billing_enqueue_us =
        mazbri_core::num::micros_u64(billing_enqueue_started.elapsed());
    let needs_callback =
        !is_callback_known_absent(done.tenant_uuid, done.tenant_product_detail.product_id);
    let needs_async_billing = usage_event.is_some() && !usage_event_produced;
    if !needs_callback && !needs_async_billing {
        let post_started = Instant::now();
        let reserved_amount = done.balance_guard.take_reserved();
        if let Some(cache) = ctx.state.balance_cache.as_ref() {
            if let Some(ev) = usage_event.as_ref() {
                cache.settle(done.tenant_uuid, reserved_amount, ev.billing_result.amount);
            } else {
                cache.release(done.tenant_uuid, reserved_amount);
            }
        }
        done.timing.post_response_us = mazbri_core::num::micros_u64(post_started.elapsed());
    } else {
        let reserved_amount = done.balance_guard.take_reserved();
        spawn_post_response_tasks(
            ctx.state,
            PostResponseTaskArgs {
                request_id: ctx.request_id.to_string(),
                trace_context: done.trace_context.clone(),
                tenant_id: done.tenant_uuid,
                product_code: Arc::clone(&req.product_id),
                body: fetched.response.body.clone(),
                status: fetched.response.status,
                error: done.response_error.clone(),
                response_bytes: done.serialized.response_bytes,
                content_type: done.serialized.content_type.clone(),
                tenant_product_id: done.tenant_product_detail.product_id,
                reserved_amount,
                upstream_route: fetched.upstream_route.clone(),
                usage_event,
                usage_event_produced,
            },
        );
    }
    let timing = &*done.timing;
    let elapsed = timing.started_at.elapsed();
    let duration_us = mazbri_core::num::micros_u64(elapsed);
    let dependency_wait_us = timing.dependency_wait_us();
    let live_upstream = fetched.served_by.is_live_upstream();
    let ledger_wire_us = super::super::retry_ledger::current_upstream_wire_us();
    let raw_wire_us = if ledger_wire_us > 0 {
        ledger_wire_us
    } else if live_upstream {
        mazbri_core::num::micros_u64(fetched.response.upstream_wire_duration)
    } else {
        0
    };
    let (client_body_read_us, upstream_service_time_us, internal_us) = compute_completed_timing(
        duration_us,
        raw_wire_us,
        timing.client_body_read_us,
        timing.cbpro_sim_delay_us,
    );
    let _ = client_body_read_us;
    record_root_span_timing(timing, upstream_service_time_us);
    let upstream_mode = fetched
        .upstream_route
        .as_ref()
        .map_or("unknown", |r| r.upstream_mode.as_ref());
    observe_proxy_histograms(
        req,
        upstream_mode,
        elapsed,
        Duration::from_micros(internal_us),
        Duration::from_micros(upstream_service_time_us),
    );
    emit_gateway_access_log(
        ctx,
        done,
        AccessTimingFields {
            duration_us,
            upstream_service_time_us: Some(upstream_service_time_us),
            dependency_wait_us,
            internal_us,
            post_response_us: timing.post_response_us,
        },
        billing_fields,
    );
}

fn compute_completed_timing(
    duration_us: u64,
    raw_wire_us: u64,
    raw_client_body_read_us: u64,
    raw_cbpro_sim_delay_us: u64,
) -> (u64, u64, u64) {
    let client_body_read_us = raw_client_body_read_us.min(duration_us);
    let upstream_service_time_us = raw_wire_us.min(duration_us.saturating_sub(client_body_read_us));
    let internal_us = duration_us
        .saturating_sub(upstream_service_time_us)
        .saturating_sub(client_body_read_us)
        .saturating_sub(raw_cbpro_sim_delay_us);
    (client_body_read_us, upstream_service_time_us, internal_us)
}

fn collect_root_span_timing_attrs(
    timing: &GatewayRequestTiming,
    upstream_service_time_us: u64,
) -> Vec<(&'static str, i64)> {
    let min_local = crate::gateway::state::LOCAL_SPAN_TIMING_MIN_US;
    let mut attrs = Vec::with_capacity(11);
    for (key, val) in [
        ("client_body_read_us", timing.client_body_read_us),
        ("ratelimit_us", timing.ratelimit_us),
        ("profile_lookup_us", timing.profile_lookup_us),
        ("nonce_check_us", timing.nonce_check_us),
        ("balance_check_us", timing.balance_check_us),
        ("product_detail_lookup_us", timing.product_detail_lookup_us),
        ("route_match_us", timing.route_match_us),
        ("cache_lookup_us", timing.cache_lookup_us),
        ("billing_enqueue_us", timing.billing_enqueue_us),
        ("post_response_us", timing.post_response_us),
    ] {
        if val >= min_local {
            attrs.push((key, i64::try_from(val).unwrap_or(i64::MAX)));
        }
    }
    if upstream_service_time_us > 0 {
        attrs.push((
            "upstream_wire_us",
            i64::try_from(upstream_service_time_us).unwrap_or(i64::MAX),
        ));
    }
    attrs
}

fn record_root_span_timing(timing: &GatewayRequestTiming, upstream_service_time_us: u64) {
    let root_span = tracing::Span::current();
    for (key, val) in collect_root_span_timing_attrs(timing, upstream_service_time_us) {
        mazbri_core::trace_spans::set_span_attr(&root_span, key, val);
    }
}

fn observe_proxy_histograms(
    req: &GatewayRequest,
    upstream_mode: &str,
    elapsed: Duration,
    internal_duration: Duration,
    wire_duration: Duration,
) {
    API_PROXY_DURATION_SECONDS
        .with_label_values(&[req.product_id.as_ref(), req.method.as_str(), upstream_mode])
        .observe(elapsed.as_secs_f64());
    GATEWAY_PLATFORM_LOCAL_SECONDS
        .with_label_values(&[req.product_id.as_ref()])
        .observe(internal_duration.as_secs_f64());
    GATEWAY_UPSTREAM_WAIT_SECONDS
        .with_label_values(&[req.product_id.as_ref(), upstream_mode])
        .observe(wire_duration.as_secs_f64());
}

fn prepare_usage_event(
    ctx: &HandlerCtx<'_>,
    done: &CompletedRequest<'_>,
    service_total_ms: i32,
) -> (
    Option<mazbri_billing::UsageOutboxEvent>,
    bool,
    AccessBillingFields,
) {
    let req = ctx.req;
    let fetched = done.fetched;
    let cost = upstream_cost(fetched);
    if !ctx.state.usage_record_enabled || ctx.state.billing_state.is_none() {
        let billing_code =
            super::super::post_response::billing_code_for_status(fetched.response.status);
        let event_id = done
            .idempotency_epoch_id
            .unwrap_or(fetched.interaction_event_id);
        return (
            None,
            false,
            AccessBillingFields {
                event_id: event_id.to_string(),
                billable: false,
                price: String::new(),
                billing_code: i16::saturating_from(billing_code.0),
                cost,
            },
        );
    }
    let built = super::super::post_response::build_usage_event(&UsageChargeContext {
        request_id: ctx.request_id,
        tenant_id: done.tenant_uuid,
        product_detail: Some(done.tenant_product_detail),
        req,
        request_size: done.request_size,
        status: fetched.response.status,
        response_bytes: done.serialized.response_bytes,
        service_total_ms,
        interaction_event_id: fetched.interaction_event_id,
        idempotency_epoch_id: done.idempotency_epoch_id,
        served_by: fetched.served_by,
        upstream_route: fetched.upstream_route.as_ref(),
    });
    let (usage_event, billable) = match built {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(
                request_id = %ctx.request_id,
                tenant_id = %done.tenant_uuid,
                product_id = %req.product_id,
                error = %err,
                "Failed to build usage event due to invalid product unit_price"
            );
            let billing_code =
                super::super::post_response::billing_code_for_status(fetched.response.status);
            let event_id = done
                .idempotency_epoch_id
                .unwrap_or(fetched.interaction_event_id);
            return (
                None,
                false,
                AccessBillingFields {
                    event_id: event_id.to_string(),
                    billable: false,
                    price: String::new(),
                    billing_code: i16::saturating_from(billing_code.0),
                    cost,
                },
            );
        }
    };
    let usage_event_produced = if billable {
        produce_usage_event(ctx, usage_event.clone())
    } else {
        false
    };
    let billing_fields = AccessBillingFields {
        event_id: usage_event.event_id.to_string(),
        billable,
        price: if billable {
            usage_event.billing_result.amount.to_string()
        } else {
            String::new()
        },
        billing_code: usage_event.billing_code.unwrap_or_default(),
        cost,
    };
    (
        billable.then_some(usage_event),
        usage_event_produced,
        billing_fields,
    )
}

pub(super) fn upstream_cost(fetched: &FetchedResponse) -> String {
    match fetched.upstream_route.as_ref() {
        Some(route) if fetched.served_by.is_live_upstream() => route.cost_price.to_string(),
        _ => "0".to_string(),
    }
}

fn produce_usage_event(ctx: &HandlerCtx<'_>, event: mazbri_billing::UsageOutboxEvent) -> bool {
    let Some(producer) = ctx.state.usage_event_producer.as_ref() else {
        return false;
    };
    match producer.try_enqueue(event) {
        Ok(()) => true,
        Err(rejected) => {
            warn!(
                request_id = %ctx.request_id,
                event_id = %rejected.event_id,
                tenant_id = %rejected.tenant_id,
                "Usage event queue full; falling back to outbox path"
            );
            false
        }
    }
}

pub(super) fn access_error_fields(done: &CompletedRequest<'_>) -> (String, &'static str) {
    let fetched = done.fetched;
    if done.serialized.success {
        return (String::new(), "");
    }
    let error_code = done
        .response_error
        .clone()
        .unwrap_or_else(|| "UPSTREAM_ERROR".to_string());
    let error_stage = if fetched.served_by == ServedBy::CbproFallback {
        "cbpro_fallback"
    } else if fetched.upstream_route.is_some() {
        "upstream"
    } else {
        "routing"
    };
    (error_code, error_stage)
}

fn emit_gateway_access_log(
    ctx: &HandlerCtx<'_>,
    done: &CompletedRequest<'_>,
    timing_fields: AccessTimingFields,
    billing_fields: AccessBillingFields,
) {
    let (claims, req) = (ctx.claims, ctx.req);
    let fetched = done.fetched;
    let route = fetched.upstream_route.as_ref();
    let live_upstream = fetched.served_by.is_live_upstream();
    let status = fetched.response.status;
    let (error_code, error_stage) = access_error_fields(done);
    let outcome = classify_outcome(&error_code, error_stage, status);
    let error_class = classify_error_class(status, done.serialized.success, &error_code);
    let header_str = |name: &str| {
        done.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(std::string::ToString::to_string)
    };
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
            trace_context: done.trace_context.clone(),
            tenant_id: Some(Arc::clone(&claims.tenant_id)),
            tenant_code: Some(Arc::clone(&claims.tenant_code)),
            product_id: Some(Arc::clone(&req.product_id)),
            supplier_id: route.map(|r| Arc::clone(&r.supplier_id)),
            supplier_code: route.map(|r| Arc::clone(&r.supplier_code)),
            channel_id: route.map(|r| Arc::clone(&r.channel_id)),
            channel_code: route.map(|r| Arc::clone(&r.channel_code)),
            attempt_order: route.map(|r| r.attempt_order),
            api_key_id: (!claims.api_key_id.is_empty()).then(|| Arc::clone(&claims.api_key_id)),
            method: req.method.clone(),
            host_header: header_str("host"),
            path: req.path.clone(),
            route_template: route.map(|r| Arc::clone(&r.route_template)),
            status_code: done.serialized.status,
            request_bytes: done.request_size,
            response_bytes: done.serialized.response_bytes,
            user_agent: (!done.user_agent.is_empty()).then(|| done.user_agent.to_string()),
            timing: timing_fields,
            billing: billing_fields,
            upstream_url: route.map(|r| Arc::clone(&r.upstream_url)),
            live_upstream,
            upstream_status_code: Some(if live_upstream { status } else { 0 }),
            client_ip: done.source_ip.to_string(),
            xff: header_str("x-forwarded-for"),
            cache_hit: fetched.served_by == ServedBy::ResponseCache,
            fallback_used: fetched.served_by == ServedBy::CbproFallback,
            retry_reasons: super::super::retry_ledger::current_retry_reasons(),
            upstream_request_id: (live_upstream
                && !fetched.response.upstream_request_id.is_empty())
            .then(|| fetched.response.upstream_request_id.clone()),
            upstream_mode: route.map_or(SnapshotStr::Static("unknown"), |r| {
                SnapshotStr::Shared(Arc::clone(&r.upstream_mode))
            }),
            contract_id: route.map_or(SnapshotStr::Static(""), |r| {
                SnapshotStr::Shared(Arc::clone(&r.contract_id))
            }),
            error_code,
            error_stage: Cow::Borrowed(error_stage),
            outcome,
            error_class,
            payload: AccessPayloadFields {
                payload_key: Cow::Owned(done.payload_key.clone()),
                biz_fingerprint: Cow::Owned(done.biz_fingerprint.clone()),
                request_body_sha256: Cow::Owned(done.request_body_sha256.clone()),
                response_body_sha256: Cow::Owned(done.response_body_sha256.clone()),
                payload_stored: done.payload_stored,
                served_by: Cow::Borrowed(fetched.served_by.as_str()),
            },
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_timing_deducts_client_read_and_upstream_wire_preserving_sum() {
        let (read_us, wire_us, internal_us) =
            compute_completed_timing(1_273_460, 73_180, 1_167_660, 0);
        assert_eq!(read_us, 1_167_660);
        assert_eq!(wire_us, 73_180);
        assert_eq!(internal_us, 32_620);
        assert_eq!(read_us + wire_us + internal_us, 1_273_460);

        // When wire + read exceeds duration_us due to clock clamping, identity still holds.
        let (read_us, wire_us, internal_us) = compute_completed_timing(100_000, 60_000, 50_000, 0);
        assert_eq!(read_us, 50_000);
        assert_eq!(wire_us, 50_000);
        assert_eq!(internal_us, 0);
        assert_eq!(read_us + wire_us + internal_us, 100_000);

        // Simulated CBPro latency is deducted from internal_us without polluting platform SLO.
        let (read_us, wire_us, internal_us) = compute_completed_timing(130_000, 0, 5_000, 120_000);
        assert_eq!(read_us, 5_000);
        assert_eq!(wire_us, 0);
        assert_eq!(internal_us, 5_000);
    }

    #[test]
    fn root_span_timing_gates_local_stages_at_1ms_and_preserves_positive_upstream_wire() {
        let mut below = GatewayRequestTiming::new(Instant::now());
        below.client_body_read_us = 0;
        below.ratelimit_us = 3;
        below.profile_lookup_us = 999;
        below.nonce_check_us = 0;
        below.balance_check_us = 3;
        below.product_detail_lookup_us = 999;
        below.route_match_us = 0;
        below.cache_lookup_us = 3;
        below.billing_enqueue_us = 999;
        below.post_response_us = 999;

        assert!(
            collect_root_span_timing_attrs(&below, 0).is_empty(),
            "sub-1ms local timings and zero upstream_wire_us must emit no attributes"
        );
        assert_eq!(
            collect_root_span_timing_attrs(&below, 350),
            vec![("upstream_wire_us", 350)],
            "sub-1ms positive upstream_wire_us must be preserved for latency attribution"
        );

        let mut above = GatewayRequestTiming::new(Instant::now());
        above.client_body_read_us = 1_000;
        above.ratelimit_us = 25_000;
        above.profile_lookup_us = 1_000;
        above.nonce_check_us = 25_000;
        above.balance_check_us = 1_000;
        above.product_detail_lookup_us = 25_000;
        above.route_match_us = 1_000;
        above.cache_lookup_us = 25_000;
        above.billing_enqueue_us = 1_000;
        above.post_response_us = 25_000;

        assert_eq!(
            collect_root_span_timing_attrs(&above, 4_200),
            vec![
                ("client_body_read_us", 1_000),
                ("ratelimit_us", 25_000),
                ("profile_lookup_us", 1_000),
                ("nonce_check_us", 25_000),
                ("balance_check_us", 1_000),
                ("product_detail_lookup_us", 25_000),
                ("route_match_us", 1_000),
                ("cache_lookup_us", 25_000),
                ("billing_enqueue_us", 1_000),
                ("post_response_us", 25_000),
                ("upstream_wire_us", 4_200),
            ]
        );
    }
}
