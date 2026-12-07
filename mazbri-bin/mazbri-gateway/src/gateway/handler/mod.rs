mod idempotency_gate;
mod ingress_auth;
mod post_commit;
mod upstream_dispatch;

use super::balance::{BalanceReservationGuard, PrecheckedProductGate};
use super::execution::{UpstreamResponse, UpstreamRouteMetadata};
use super::idempotency::{IdempotencyInFlightGuard, ReplayedIdempotencyResponse};
use super::metrics::{ConnectionGuard, extract_user_agent};
use super::post_response::content_length;
use super::rejection_log::{AccessLogged, RejectionSlot};
use super::response::ProxyError;
use super::serializer::SerializedProxyResponse;
use super::state::{GatewayHttpPath, GatewayRequestTiming};
use super::validation::{GatewayRequest, GatewayRequestPayload};
use crate::auth::ActualRequestBytes;
use crate::auth::claims::MazbriClaims;
use crate::crypto::TenantCryptoProfile;
use crate::router::AppState;
use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use idempotency_gate::{
    ReplayResponseArgs, build_idempotency_replay_response, settle_idempotency_guard,
};
use ingress_auth::{PrepareStageArgs, PreparedRequestOutcome, run_request_prepare_stage};
use mazbri_core::TraceContext;
use mazbri_core::crypto::transport::TransportEnvelope;
use mazbri_product::service::TenantProductDetail;
use post_commit::{encrypt_stage, finish_request, record_bandwidth, serialize_stage};
use rust_decimal::Decimal;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument as _;
use upstream_dispatch::{
    UpstreamStageArgs, run_route_match_stage, run_upstream_stage, spawn_cache_populate,
};
use uuid::Uuid;

pub(crate) const PRODUCT_ACCESS_DENIED: &str = "产品访问被拒绝";

/// `unified_gateway_handler` 依次提取的请求扩展。
type GatewayHandlerExtensions = (
    Extension<TraceContext>,
    Extension<MazbriClaims>,
    Extension<GatewayRequestTiming>,
    Extension<GatewayRequestPayload>,
    Extension<GatewayHttpPath>,
    Option<Extension<ActualRequestBytes>>,
    Option<Extension<RejectionSlot>>,
    Option<Extension<PrecheckedProductGate>>,
    Option<Extension<TenantProductDetail>>,
);

/// 处理函数各阶段共享的只读上下文。
pub(super) struct HandlerCtx<'a> {
    pub(super) state: &'a AppState,
    pub(super) claims: &'a MazbriClaims,
    pub(super) req: &'a GatewayRequest,
    pub(super) request_id: &'a str,
}

/// 幂等检查结果：重放已完成明文封装或持有 60s 租约继续处理。
pub(super) enum IdempotencyStage {
    Replay(ReplayedIdempotencyResponse),
    Proceed(Option<IdempotencyInFlightGuard>),
}

/// 缓存命中或上游执行得到的响应。
pub(super) struct FetchedResponse {
    pub(super) response: UpstreamResponse,
    pub(super) interaction_event_id: Uuid,
    pub(super) upstream_route: Option<UpstreamRouteMetadata>,
    pub(super) from_cache: bool,
    pub(super) from_cbpro_fallback: bool,
    pub(super) cache_key: String,
    pub(super) cache_lookup_us: u64,
    pub(super) cache_lookup_elapsed: Duration,
    /// Full-precision wall duration of `fetch_response` for `OTel` upstream span and hop calculation.
    pub(super) fetch_wall_duration: Duration,
}

/// 响应完成后用于后置任务、指标与访问日志的输入。
pub(super) struct CompletedRequest<'a> {
    pub(super) fetched: &'a FetchedResponse,
    pub(super) serialized: &'a SerializedProxyResponse,
    pub(super) response_error: Option<String>,
    pub(super) request_size: u64,
    pub(super) timing: &'a mut GatewayRequestTiming,
    pub(super) headers: &'a HeaderMap,
    pub(super) source_ip: &'a str,
    pub(super) user_agent: &'a str,
    pub(super) trace_context: &'a TraceContext,
    pub(super) tenant_uuid: Uuid,
    pub(super) tenant_product_detail: &'a TenantProductDetail,
    pub(super) idempotency_epoch_id: Option<Uuid>,
    pub(super) reserved_amount: Decimal,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn unified_gateway_handler(
    State(state): State<AppState>,
    (
        Extension(trace_context),
        Extension(claims),
        Extension(mut timing),
        Extension(body_payload),
        Extension(http_path),
        actual_request_bytes,
        rejection_slot,
        prechecked_gate,
        tenant_product_detail_ext,
    ): GatewayHandlerExtensions,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ProxyError> {
    let request_id = Arc::clone(&trace_context.request_id);
    let source_ip = state
        .ip_extractor
        .extract_or_unknown(&headers, Some(peer_addr));
    let user_agent = extract_user_agent(&headers);
    let request_size = actual_request_bytes.map_or_else(
        || content_length(&headers) as u64,
        |Extension(b)| b.0 as u64,
    );
    let _conn_guard = ConnectionGuard::new();

    let prepare_span = tracing::info_span!(
        "request_prepare",
        request_id = %request_id,
        tenant_code = %claims.tenant_code,
        product_id = tracing::field::Empty,
    );
    let prepared = run_request_prepare_stage(
        &prepare_span,
        PrepareStageArgs {
            state: &state,
            claims: &claims,
            request_id: &request_id,
            body_payload,
            http_path: &http_path.0,
            rejection_slot: rejection_slot.as_ref().map(|Extension(slot)| slot),
            prechecked_gate,
            tenant_product_detail_ext,
            source_ip: &source_ip,
            request_size,
            timing: &mut timing,
        },
    )
    .instrument(prepare_span.clone())
    .await;
    let prepared = match prepared {
        Ok(Ok(outcome)) => {
            drop(prepare_span);
            outcome
        }
        Ok(Err(early_response)) => {
            drop(prepare_span);
            return Ok(early_response);
        }
        Err(err) => {
            super::stage_log::mark_stage_span_failed(&prepare_span, "request_prepare");
            drop(prepare_span);
            return Err(err);
        }
    };

    dispatch_prepared_outcome(
        prepared,
        DispatchOutcomeArgs {
            state: &state,
            claims: &claims,
            request_id: &request_id,
            http_path: &http_path.0,
            headers: &headers,
            source_ip: &source_ip,
            user_agent: &user_agent,
            trace_context: &trace_context,
            request_size,
            timing: &mut timing,
        },
    )
    .await
}

struct DispatchOutcomeArgs<'a> {
    state: &'a AppState,
    claims: &'a MazbriClaims,
    request_id: &'a str,
    http_path: &'a str,
    headers: &'a HeaderMap,
    source_ip: &'a str,
    user_agent: &'a str,
    trace_context: &'a TraceContext,
    request_size: u64,
    timing: &'a mut GatewayRequestTiming,
}

async fn dispatch_prepared_outcome(
    prepared: PreparedRequestOutcome,
    args: DispatchOutcomeArgs<'_>,
) -> Result<Response, ProxyError> {
    match prepared {
        PreparedRequestOutcome::Replay {
            req,
            tenant_uuid,
            crypto_profile,
            replayed,
        } => {
            let ctx = HandlerCtx {
                state: args.state,
                claims: args.claims,
                req: &req,
                request_id: args.request_id,
            };
            Box::pin(build_idempotency_replay_response(
                &ctx,
                ReplayResponseArgs {
                    tenant_uuid,
                    crypto_profile: &crypto_profile,
                    replayed: &replayed,
                    http_path: args.http_path,
                    timing: args.timing,
                    headers: args.headers,
                    source_ip: args.source_ip,
                    user_agent: args.user_agent,
                    trace_context: args.trace_context,
                    request_size: args.request_size,
                },
            ))
            .await
        }
        PreparedRequestOutcome::Proceed {
            req,
            tenant_uuid,
            crypto_profile,
            tenant_product_detail,
            idem_guard,
            balance_guard,
        } => {
            let ctx = HandlerCtx {
                state: args.state,
                claims: args.claims,
                req: &req,
                request_id: args.request_id,
            };
            Box::pin(execute_live_gateway_pipeline(
                &ctx,
                LivePipelineArgs {
                    tenant_uuid,
                    tenant_product_detail: &tenant_product_detail,
                    crypto_profile: &crypto_profile,
                    http_path: args.http_path,
                    headers: args.headers,
                    source_ip: args.source_ip,
                    user_agent: args.user_agent,
                    trace_context: args.trace_context,
                    request_size: args.request_size,
                    timing: args.timing,
                    idem_guard,
                    balance_guard,
                },
            ))
            .await
        }
    }
}

struct LivePipelineArgs<'a> {
    tenant_uuid: Uuid,
    tenant_product_detail: &'a TenantProductDetail,
    crypto_profile: &'a TenantCryptoProfile,
    http_path: &'a str,
    headers: &'a HeaderMap,
    source_ip: &'a str,
    user_agent: &'a str,
    trace_context: &'a TraceContext,
    request_size: u64,
    timing: &'a mut GatewayRequestTiming,
    idem_guard: Option<super::idempotency::IdempotencyInFlightGuard>,
    balance_guard: BalanceReservationGuard,
}

async fn execute_live_gateway_pipeline(
    ctx: &HandlerCtx<'_>,
    mut args: LivePipelineArgs<'_>,
) -> Result<Response, ProxyError> {
    let fallback_enabled =
        args.tenant_product_detail.cb_pro_enabled && args.tenant_product_detail.cb_pro_fallback;
    let enc_mode = args.crypto_profile.encryption_mode.as_str();
    let (cache_allowed, cache_key) = run_route_match_stage(
        ctx,
        args.tenant_uuid,
        args.tenant_product_detail.response_cache.enabled,
        enc_mode != "none",
        args.timing,
    )
    .await;

    let fetched = match run_upstream_stage(
        ctx,
        UpstreamStageArgs {
            tenant_uuid: args.tenant_uuid,
            encryption_mode: enc_mode,
            fallback_enabled,
            cache_allowed,
            cache_key,
            trace_context: args.trace_context,
        },
        args.timing,
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(err) => {
            release_guards(&mut args.idem_guard, &mut args.balance_guard).await;
            return Err(err);
        }
    };
    let status = fetched.response.status;
    let response_error = (!(200..300).contains(&status)).then(|| fetched.response.error.clone());
    let serialized = match serialize_stage(ctx, &fetched.response, response_error.as_deref()) {
        Ok(s) => s,
        Err(err) => {
            release_guards(&mut args.idem_guard, &mut args.balance_guard).await;
            return Err(err);
        }
    };
    record_bandwidth(
        ctx,
        args.timing,
        args.tenant_uuid,
        args.request_size,
        &serialized,
        &fetched,
    );
    let encrypted_response = match encrypt_stage(
        ctx,
        args.tenant_uuid,
        args.crypto_profile,
        &serialized,
        args.http_path,
    )
    .await
    {
        Ok(enc) => enc,
        Err(err) => {
            release_guards(&mut args.idem_guard, &mut args.balance_guard).await;
            return Err(err);
        }
    };
    finalize_live_response(
        ctx,
        args,
        &fetched,
        serialized,
        response_error,
        encrypted_response,
        cache_allowed,
    )
    .await
}

async fn finalize_live_response(
    ctx: &HandlerCtx<'_>,
    mut args: LivePipelineArgs<'_>,
    fetched: &FetchedResponse,
    serialized: SerializedProxyResponse,
    response_error: Option<String>,
    encrypted_response: Option<TransportEnvelope>,
    cache_allowed: bool,
) -> Result<Response, ProxyError> {
    let status = fetched.response.status;
    let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let enc_mode = args.crypto_profile.encryption_mode.as_str();
    spawn_cache_populate(
        ctx,
        args.tenant_uuid,
        enc_mode,
        fetched,
        cache_allowed,
        args.trace_context,
    );
    let idempotency_epoch_id = settle_idempotency_guard(
        args.idem_guard,
        status,
        &serialized,
        fetched.from_cbpro_fallback,
        enc_mode,
    )
    .await;
    let reserved_amount = args.balance_guard.take_reserved();
    finish_request(
        ctx,
        &mut CompletedRequest {
            fetched,
            serialized: &serialized,
            response_error,
            request_size: args.request_size,
            timing: args.timing,
            headers: args.headers,
            source_ip: args.source_ip,
            user_agent: args.user_agent,
            trace_context: args.trace_context,
            tenant_uuid: args.tenant_uuid,
            tenant_product_detail: args.tenant_product_detail,
            idempotency_epoch_id,
            reserved_amount,
        },
    );
    let mut response = build_response(http_status, encrypted_response, serialized.bytes)?;
    response.extensions_mut().insert(AccessLogged);
    Ok(response)
}

async fn release_guards(
    idem_guard: &mut Option<super::idempotency::IdempotencyInFlightGuard>,
    balance_guard: &mut BalanceReservationGuard,
) {
    if let Some(g) = idem_guard {
        g.release_now().await;
    }
    balance_guard.release_now();
}

fn build_response(
    http_status: StatusCode,
    encrypted_response: Option<TransportEnvelope>,
    bytes: Vec<u8>,
) -> Result<Response, ProxyError> {
    if let Some(encrypted) = encrypted_response {
        return Ok((http_status, Json(encrypted)).into_response());
    }
    Response::builder()
        .status(http_status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .map_err(|error| {
            ProxyError::InternalError(format!("failed to build proxy response: {error}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::claims::{AccountType, MazbriClaims};

    fn sample_claims(tenant_id: &str) -> MazbriClaims {
        MazbriClaims {
            sub: tenant_id.to_string(),
            exp: 9_999_999_999,
            iat: 1_700_000_000,
            iss: "mazbri.com".to_string(),
            jti: Uuid::new_v4().to_string(),
            tenant_id: tenant_id.to_string(),
            tenant_code: "T-001".to_string(),
            tenant_name: "Demo".to_string(),
            api_key_id: Uuid::new_v4().to_string(),
            account_type: AccountType::Standard,
            scopes: vec!["api:read".to_string()],
        }
    }

    #[test]
    fn validate_claims_tenant_accepts_uuid_and_rejects_invalid_with_forbidden() {
        let valid_id = Uuid::new_v4();
        let ok =
            ingress_auth::validate_claims_tenant(&sample_claims(&valid_id.to_string()), "req-1")
                .expect("valid uuid");
        assert_eq!(ok, valid_id);

        let err = ingress_auth::validate_claims_tenant(&sample_claims("not-a-uuid"), "req-2")
            .expect_err("invalid tenant_id must fail");
        assert!(matches!(err, ProxyError::Forbidden(_)));
    }

    #[test]
    fn build_response_sets_status_and_json_content_type() {
        let plain = build_response(StatusCode::OK, None, br#"{"ok":true}"#.to_vec())
            .expect("plain response");
        assert_eq!(plain.status(), StatusCode::OK);
        assert_eq!(
            plain
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );

        let env = TransportEnvelope {
            encrypted: true,
            data_alg: "aes-256-gcm".to_string(),
            mac_alg: None,
            timestamp: 1_700_000_000,
            nonce: "AAAA".to_string(),
            iv: "BBBB".to_string(),
            ciphertext: "CCCC".to_string(),
            tag: "DDDD".to_string(),
            signature: String::new(),
        };
        let enc = build_response(StatusCode::CREATED, Some(env), Vec::new()).expect("enc response");
        assert_eq!(enc.status(), StatusCode::CREATED);
    }

    #[test]
    fn post_commit_upstream_cost_zeroes_cache_and_fallback_hits() {
        let route = UpstreamRouteMetadata {
            supplier_id: Uuid::new_v4().to_string(),
            supplier_code: "SUP1".to_string(),
            channel_id: Uuid::new_v4().to_string(),
            channel_code: "CH1".to_string(),
            upstream_url: "https://upstream.example.com".to_string(),
            route_template: "/v1/op".to_string(),
            attempt_order: 1,
            upstream_mode: "http_json".to_string(),
            contract_id: String::new(),
            cost_price: "0.025000".to_string(),
        };
        let make_fetched = |from_cache: bool, from_cbpro_fallback: bool| FetchedResponse {
            response: UpstreamResponse {
                status: 200,
                body: crate::gateway::execution::ProxyBody::Empty,
                error: String::new(),
                content_type: None,
                body_bytes_len: 0,
                upstream_wire_duration: Duration::ZERO,
                upstream_request_id: String::new(),
            },
            interaction_event_id: Uuid::new_v4(),
            upstream_route: Some(route.clone()),
            from_cache,
            from_cbpro_fallback,
            cache_key: String::new(),
            cache_lookup_us: 0,
            cache_lookup_elapsed: Duration::ZERO,
            fetch_wall_duration: Duration::ZERO,
        };
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(false, false)),
            "0.025000"
        );
        assert_eq!(post_commit::upstream_cost(&make_fetched(true, false)), "0");
        assert_eq!(post_commit::upstream_cost(&make_fetched(false, true)), "0");
    }
}
