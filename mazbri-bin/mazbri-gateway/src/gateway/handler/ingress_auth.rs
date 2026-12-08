use super::idempotency_gate::idempotency_stage;
use super::{HandlerCtx, IdempotencyStage, PRODUCT_ACCESS_DENIED};
use crate::auth::claims::MazbriClaims;
use crate::crypto::TenantCryptoProfile;
use crate::gateway::balance::{
    BalanceReservationGuard, PrecheckedProductGate, enforce_product_and_balance_gate,
    map_product_lookup_error,
};
use crate::gateway::idempotency::{IdempotencyInFlightGuard, ReplayedIdempotencyResponse};
use crate::gateway::rejection_log::RejectionSlot;
use crate::gateway::response::ProxyError;
use crate::gateway::state::GatewayRequestTiming;
use crate::gateway::validation::{GatewayRequest, GatewayRequestPayload, sanitize_input};
use crate::ratelimit::{LocalRateLimitDecision, LocalRateLimitInput};
use crate::router::AppState;
use axum::{extract::Extension, response::IntoResponse as _, response::Response};
use mazbri_core::num::SaturatingFrom;
use mazbri_core::validate_tenant_id;
use mazbri_product::service::TenantProductDetail;
use mazbri_product::{ProductLookupOutcome, ProductLookupSource};
use std::time::{Duration, Instant};
use tracing::{Instrument as _, warn};
use uuid::Uuid;

const TENANT_ACCESS_DENIED: &str = "无法访问请求的资源";

pub(super) struct PrepareStageArgs<'a> {
    pub(super) state: &'a AppState,
    pub(super) claims: &'a MazbriClaims,
    pub(super) request_id: &'a str,
    pub(super) body_payload: GatewayRequestPayload,
    pub(super) http_path: &'a str,
    pub(super) rejection_slot: Option<&'a RejectionSlot>,
    pub(super) prechecked_gate: Option<Extension<PrecheckedProductGate>>,
    pub(super) tenant_product_detail_ext: Option<Extension<TenantProductDetail>>,
    pub(super) source_ip: &'a str,
    pub(super) request_size: u64,
    pub(super) timing: &'a mut GatewayRequestTiming,
}

pub(super) enum PreparedRequestOutcome {
    Replay {
        req: GatewayRequest,
        tenant_uuid: Uuid,
        crypto_profile: TenantCryptoProfile,
        replayed: ReplayedIdempotencyResponse,
    },
    Proceed {
        req: GatewayRequest,
        tenant_uuid: Uuid,
        crypto_profile: TenantCryptoProfile,
        tenant_product_detail: Box<TenantProductDetail>,
        idem_guard: Option<IdempotencyInFlightGuard>,
        balance_guard: BalanceReservationGuard,
    },
}

pub(super) async fn run_request_prepare_stage(
    args: PrepareStageArgs<'_>,
) -> Result<Result<PreparedRequestOutcome, Response>, ProxyError> {
    let tenant_uuid = validate_claims_tenant(args.claims, args.request_id)?;

    let (req, crypto_profile, request_was_encrypted) =
        decrypt_and_validate_payload(DecryptPayloadArgs {
            state: args.state,
            claims: args.claims,
            request_id: args.request_id,
            tenant_uuid,
            body_payload: args.body_payload,
            http_path: args.http_path,
            rejection_slot: args.rejection_slot,
            timing: args.timing,
        })
        .await?;
    let root_span = tracing::Span::current();
    mazbri_core::trace_spans::set_span_attr(&root_span, "product_id", req.product_id.clone());
    let ctx = HandlerCtx {
        state: args.state,
        claims: args.claims,
        req: &req,
        request_id: args.request_id,
    };
    if let Some(resp) = check_post_decrypt_api_ratelimit(
        &ctx,
        request_was_encrypted,
        tenant_uuid,
        args.source_ip,
        args.request_size,
    ) {
        if let Some(slot) = args.rejection_slot {
            slot.set_dependency_wait_us(args.timing.dependency_wait_us());
        }
        return Ok(Err(resp));
    }
    let (tenant_product_detail, mut balance_guard) = match resolve_product_and_reserve_balance(
        &ctx,
        tenant_uuid,
        args.prechecked_gate,
        args.tenant_product_detail_ext,
        args.timing,
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(resp)) => {
            if let Some(slot) = args.rejection_slot {
                slot.set_dependency_wait_us(args.timing.dependency_wait_us());
            }
            return Ok(Err(resp));
        }
        Err(err) => {
            if let Some(slot) = args.rejection_slot {
                slot.set_dependency_wait_us(args.timing.dependency_wait_us());
            }
            return Err(err);
        }
    };
    match idempotency_stage(&ctx, tenant_uuid).await? {
        IdempotencyStage::Replay(replayed) => {
            balance_guard.release_now();
            Ok(Ok(PreparedRequestOutcome::Replay {
                req,
                tenant_uuid,
                crypto_profile,
                replayed,
            }))
        }
        IdempotencyStage::Proceed(guard) => Ok(Ok(PreparedRequestOutcome::Proceed {
            req,
            tenant_uuid,
            crypto_profile,
            tenant_product_detail: Box::new(tenant_product_detail),
            idem_guard: guard,
            balance_guard,
        })),
    }
}

struct DecryptPayloadArgs<'a> {
    pub(super) state: &'a AppState,
    pub(super) claims: &'a MazbriClaims,
    pub(super) request_id: &'a str,
    tenant_uuid: Uuid,
    body_payload: super::super::validation::GatewayRequestPayload,
    pub(super) http_path: &'a str,
    pub(super) rejection_slot: Option<&'a RejectionSlot>,
    pub(super) timing: &'a mut GatewayRequestTiming,
}

async fn decrypt_and_validate_payload(
    args: DecryptPayloadArgs<'_>,
) -> Result<(GatewayRequest, TenantCryptoProfile, bool), ProxyError> {
    let is_encrypted_payload = matches!(args.body_payload, GatewayRequestPayload::Encrypted(_));
    let (req, crypto_profile, request_was_encrypted, crypto_timing) = if is_encrypted_payload {
        let transport_span = tracing::info_span!(
            "transport",
            request_id = %args.request_id,
            tenant_code = %args.claims.tenant_code,
            product_id = tracing::field::Empty,
        );
        let decrypted = args
            .state
            .proxy_state
            .crypto_state
            .decrypt_request_value(args.tenant_uuid, args.body_payload, args.http_path)
            .instrument(transport_span.clone())
            .await;
        match decrypted {
            Ok(tuple) => {
                transport_span.record("product_id", tuple.0.product_id.as_str());
                drop(transport_span);
                tuple
            }
            Err(err) => {
                super::super::stage_log::mark_stage_span_failed(&transport_span, "transport");
                return Err(err);
            }
        }
    } else {
        match args
            .state
            .proxy_state
            .crypto_state
            .decrypt_request_value(args.tenant_uuid, args.body_payload, args.http_path)
            .await
        {
            Ok(tuple) => tuple,
            Err(err) => {
                let err_span = tracing::info_span!(
                    "transport",
                    request_id = %args.request_id,
                    tenant_code = %args.claims.tenant_code,
                );
                let _entered = err_span.enter();
                super::super::stage_log::mark_stage_span_failed(&err_span, "transport");
                return Err(err);
            }
        }
    };
    args.timing.nonce_check_us = crypto_timing.nonce;
    if request_was_encrypted && let Some(slot) = args.rejection_slot {
        slot.update_inner_request(req.product_id.clone(), req.method.clone(), req.path.clone());
    }
    req.validate()?;
    if !args.claims.can_invoke_method(&req.method) {
        return Err(ProxyError::Forbidden(
            "权限不足：缺少所需的接口调用作用域".to_string(),
        ));
    }
    Ok((req, crypto_profile, request_was_encrypted))
}

fn check_post_decrypt_api_ratelimit(
    ctx: &HandlerCtx<'_>,
    request_was_encrypted: bool,
    tenant_uuid: Uuid,
    source_ip: &str,
    request_size: u64,
) -> Option<Response> {
    if !request_was_encrypted {
        return None;
    }
    let Some(LocalRateLimitDecision::Deny {
        retry_after_ms,
        reason,
        quota,
        ..
    }) = ctx
        .state
        .proxy_state
        .local_ratelimiter
        .check_api_limit_only(&LocalRateLimitInput {
            tenant_id: tenant_uuid,
            product_id: Some(ctx.req.product_id.clone()),
            api_endpoint: ctx.req.path.clone(),
            client_ip: source_ip.to_string(),
            request_bytes: request_size,
        })
    else {
        return None;
    };
    super::super::stage_log::stage_span("ratelimit_inner", Duration::ZERO)
        .product(&ctx.req.product_id)
        .tenant(&ctx.claims.tenant_code)
        .request_id(ctx.request_id)
        .error_code("RATE_LIMIT_EXCEEDED")
        .failed()
        .record();
    Some(crate::auth::middleware::rate_limit_error_response(
        i32::saturating_from((retry_after_ms / 1000).max(1)),
        &reason,
        quota,
    ))
}

async fn resolve_product_and_reserve_balance(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    prechecked_gate: Option<Extension<PrecheckedProductGate>>,
    tenant_product_detail_ext: Option<Extension<TenantProductDetail>>,
    timing: &mut GatewayRequestTiming,
) -> Result<Result<(TenantProductDetail, BalanceReservationGuard), Response>, ProxyError> {
    match prechecked_gate {
        Some(Extension(gate)) => {
            let guard = gate.take_guard(tenant_uuid);
            Ok(Ok((gate.detail, guard)))
        }
        None if ctx.state.balance_check_enabled => {
            match enforce_product_and_balance_gate(
                ctx.state,
                tenant_uuid,
                &ctx.req.product_id,
                ctx.request_id,
                &ctx.claims.tenant_code,
                timing,
            )
            .await
            {
                Ok(res) => Ok(Ok(res)),
                Err(rejection) => Ok(Err(rejection.into_response())),
            }
        }
        None => {
            let detail =
                resolve_product_detail(ctx, tenant_uuid, tenant_product_detail_ext, timing).await?;
            if ctx.state.usage_record_enabled {
                super::super::post_response::build_billing_calculator(Some(&detail))
                    .map_err(ProxyError::InternalError)?;
            }
            Ok(Ok((detail, BalanceReservationGuard::none(tenant_uuid))))
        }
    }
}

pub(super) fn validate_claims_tenant(
    claims: &MazbriClaims,
    request_id: &str,
) -> Result<Uuid, ProxyError> {
    validate_tenant_id(&claims.tenant_id).map_err(|e| {
        tracing::warn!(
            tenant_id = %sanitize_input(&claims.tenant_id),
            request_id = %request_id,
            error = %e,
            "Gateway rejected request: invalid tenant_id in JWT claims"
        );
        ProxyError::Forbidden(TENANT_ACCESS_DENIED.to_string())
    })
}

async fn resolve_product_detail(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    from_extension: Option<Extension<TenantProductDetail>>,
    timing: &mut GatewayRequestTiming,
) -> Result<TenantProductDetail, ProxyError> {
    if let Some(Extension(detail)) = from_extension {
        return Ok(detail);
    }
    let (request_id, claims, req) = (ctx.request_id, ctx.claims, ctx.req);
    let started_at = Instant::now();
    let result = ctx
        .state
        .proxy_state
        .product_service
        .get_tenant_product_config_with_source(tenant_uuid, &req.product_id)
        .await;
    let elapsed = started_at.elapsed();
    timing.product_detail_lookup_us = mazbri_core::num::micros_u64(elapsed);

    match result {
        Ok(ProductLookupOutcome {
            detail: Some(detail),
            source,
        }) => {
            if source == ProductLookupSource::ColdFetched {
                super::super::stage_log::stage_span("product_detail_lookup", elapsed)
                    .product(&req.product_id)
                    .tenant(&claims.tenant_code)
                    .request_id(request_id)
                    .record();
            }
            Ok(detail)
        }
        Ok(ProductLookupOutcome { detail: None, .. }) => {
            warn!(
                "[{}] Tenant [{}] attempted to access unauthorized or disabled product: {}",
                request_id,
                claims.tenant_code,
                sanitize_input(&req.product_id)
            );
            let err = ProxyError::Forbidden(PRODUCT_ACCESS_DENIED.to_string());
            super::super::stage_log::stage_span("product_detail_lookup", elapsed)
                .product(&req.product_id)
                .tenant(&claims.tenant_code)
                .request_id(request_id)
                .error_code(err.error_code())
                .failed()
                .record();
            Err(err)
        }
        Err(error) => {
            warn!(
                tenant_id = %tenant_uuid,
                product_id = %sanitize_input(&req.product_id),
                error = %error,
                "Gateway failed to resolve tenant product configuration"
            );
            let err = map_product_lookup_error(&error);
            super::super::stage_log::stage_span("product_detail_lookup", elapsed)
                .product(&req.product_id)
                .tenant(&claims.tenant_code)
                .request_id(request_id)
                .error_code(err.error_code())
                .failed()
                .record();
            Err(err)
        }
    }
}
