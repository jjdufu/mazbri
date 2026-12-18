mod idempotency_gate;
mod ingress_auth;
mod post_commit;
mod upstream_dispatch;

use super::balance::{BalanceReservationGuard, PrecheckedProductGate};
use super::execution::{
    ProxyBody, UpstreamResponse, UpstreamRouteMetadata, ValidatedJsonStr,
    extract_pure_business_bytes, resolve_cbpro_scope_and_fingerprint,
};
use super::files_download::{
    PdfFileTokenPayload, build_pdf_download_url, rewrite_outbound_pdf_url,
};
use super::idempotency::{
    IDEMPOTENCY_COMPLETED_TTL_SECS, IdempotencyInFlightGuard, ReplayedIdempotencyResponse,
};
use super::metrics::{ConnectionGuard, extract_user_agent};
use super::post_response::content_length;
use super::rejection_log::{AccessLogged, RejectionSlot};
use super::response::ProxyError;
use super::serializer::SerializedProxyResponse;
use super::state::{GatewayHttpPath, GatewayRequestTiming};
use super::validation::{GatewayRequest, GatewayRequestPayload};
use crate::auth::ActualRequestBytes;
use crate::auth::claims::MazbriClaims;
use crate::crypto::{CachedTenantCryptoProfile, CachedTenantKeyMaterial};
use crate::router::AppState;
use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use idempotency_gate::{
    ReplayResponseArgs, SettleIdempotencyArgs, build_idempotency_replay_response,
    settle_idempotency_guard,
};
use ingress_auth::{PrepareStageArgs, PreparedRequestOutcome, run_request_prepare_stage};
use mazbri_billing::ServedBy;
use mazbri_core::TraceContext;
use mazbri_core::crypto::transport::TransportEnvelope;
use mazbri_payload_vault::{
    AuditArchiveBundle, PayloadArchiveEvent, SnapshotCaptureSpec, VaultEncryptionMode,
    build_audit_object_key, sanitize_audit_headers, sha256_hex,
};
use mazbri_product::model::TenantProductDetail;
use post_commit::{encrypt_stage, finish_request, record_bandwidth, serialize_stage};
use std::net::SocketAddr;
use std::sync::Arc;
use upstream_dispatch::{
    UpstreamStageArgs, execute_live_upstream_only, run_route_match_stage, run_upstream_stage,
    spawn_cache_populate,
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
    pub(super) served_by: ServedBy,
    pub(super) pdf_object_key: Option<String>,
    pub(super) cache_key: String,
    pub(super) cache_lookup_us: u64,
    pub(super) cbpro_sim_delay_us: u64,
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
    pub(super) balance_guard: &'a mut BalanceReservationGuard,
    pub(super) payload_key: String,
    pub(super) biz_fingerprint: String,
    pub(super) request_body_sha256: String,
    pub(super) response_body_sha256: String,
    pub(super) payload_stored: bool,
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

    let prepared = match run_request_prepare_stage(PrepareStageArgs {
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
    })
    .await?
    {
        Ok(outcome) => outcome,
        Err(early_response) => return Ok(early_response),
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
            tenant_key,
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
                    tenant_key: tenant_key.as_ref(),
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
            tenant_key,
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
                    tenant_key: tenant_key.as_ref(),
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
    crypto_profile: &'a CachedTenantCryptoProfile,
    tenant_key: Option<&'a Arc<CachedTenantKeyMaterial>>,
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

fn solidify_proxy_body(body: &mut ProxyBody) {
    if let ProxyBody::JsonRawStr(raw) = body
        && let Ok(validated) = ValidatedJsonStr::try_parse(raw.as_ref().to_string())
    {
        *body = ProxyBody::ValidatedJsonRawStr(validated);
    }
}

fn try_rewrite_outbound_pdf(
    ctx: &HandlerCtx<'_>,
    args: &LivePipelineArgs<'_>,
    fetched: &mut FetchedResponse,
    scope_key: &str,
    biz_fingerprint: &str,
) -> Result<Option<usize>, ()> {
    let Some(ref pdf_key) = fetched.pdf_object_key else {
        return Ok(None);
    };
    let Some(ref pdf_path) = args
        .tenant_product_detail
        .config
        .cbpro
        .pdf_cache_url_jsonpath
    else {
        return Ok(None);
    };
    let Some(ref files_cfg) = ctx.state.proxy_state.payload_files else {
        return Err(());
    };
    let exp = chrono::Utc::now()
        .timestamp()
        .saturating_add(i64::try_from(files_cfg.token_ttl_secs).unwrap_or(1_800));
    let payload = PdfFileTokenPayload {
        v: 1,
        tenant_id: args.tenant_uuid.to_string(),
        scope_key: scope_key.to_string(),
        product_id: ctx.req.product_id.to_string(),
        biz_fingerprint: biz_fingerprint.to_string(),
        pdf_object_key: pdf_key.clone(),
        exp,
    };
    let Ok(download_url) = build_pdf_download_url(files_cfg, &payload) else {
        return Err(());
    };
    if !rewrite_outbound_pdf_url(&mut fetched.response.body, pdf_path, &download_url) {
        return Err(());
    }
    fetched.response.body_bytes_len =
        u64::try_from(extract_pure_business_bytes(&fetched.response.body).len())
            .unwrap_or(u64::MAX);
    let ttl_clamp = usize::try_from(files_cfg.token_ttl_secs)
        .unwrap_or(IDEMPOTENCY_COMPLETED_TTL_SECS)
        .min(IDEMPOTENCY_COMPLETED_TTL_SECS);
    Ok(Some(ttl_clamp))
}

const FULL_AUDIT_PAYLOAD_LIMIT_BYTES: usize = 1_048_576;
const SNAPSHOT_ONLY_RESP_LIMIT_BYTES: usize = 2 * 1_048_576;

struct ArchiveSubmission<'a> {
    ctx: &'a HandlerCtx<'a>,
    args: &'a LivePipelineArgs<'a>,
    fetched: &'a FetchedResponse,
    scope_key: &'a str,
    biz_fingerprint: &'a str,
    req_body_bytes: &'a [u8],
    request_body_sha256: &'a str,
    pure_resp_bytes: &'a [u8],
    response_body_sha256: &'a str,
}

/// `fallback_only` / 显式启用 `cb_pro_fallback` 且未配置 `base_ttl_secs` 时的默认快照 TTL（秒）。
const CBPRO_FALLBACK_TTL_SECS: u64 = 300;

fn build_snapshot_capture_spec(
    sub: &ArchiveSubmission<'_>,
    vault_encryption: VaultEncryptionMode,
    response_ct: &str,
    now_ms: i64,
) -> Option<SnapshotCaptureSpec> {
    if !sub.args.tenant_product_detail.cb_pro_enabled {
        return None;
    }
    let policy = &sub.args.tenant_product_detail.config.cbpro;
    let capture_mode = policy.vault_capture_mode.trim();
    let live_upstream = sub.fetched.served_by.is_live_upstream();
    let snapshot_ttl_secs = if policy.base_ttl_secs > 0 {
        policy.base_ttl_secs
    } else if policy.mode.trim() == "fallback_only"
        || sub.args.tenant_product_detail.cb_pro_fallback
    {
        CBPRO_FALLBACK_TTL_SECS
    } else {
        0
    };
    if !(live_upstream
        && capture_mode == "audit_and_cbpro"
        && snapshot_ttl_secs > 0
        && (200..300).contains(&sub.fetched.response.status)
        && !sub.scope_key.is_empty()
        && sub.biz_fingerprint.len() == 64)
    {
        return None;
    }
    Some(SnapshotCaptureSpec {
        scope_key: sub.scope_key.to_string(),
        product_id: sub.ctx.req.product_id.to_string(),
        biz_fingerprint: sub.biz_fingerprint.to_string(),
        vault_encryption,
        cacheable_biz_rule: policy.cacheable_biz_rule.clone(),
        pdf_cache_url_jsonpath: policy.pdf_cache_url_jsonpath.clone(),
        base_ttl_secs: snapshot_ttl_secs,
        status_code: sub.fetched.response.status,
        response_ct: response_ct.to_string(),
        response_sha256: sub.response_body_sha256.to_string(),
        request_id: sub.ctx.request_id.to_string(),
        upstream_at_unix_ms: now_ms,
        expires_at_unix_ms: now_ms.saturating_add(
            i64::try_from(snapshot_ttl_secs.saturating_mul(1_000)).unwrap_or(i64::MAX),
        ),
    })
}

fn build_audit_bundle(
    sub: &ArchiveSubmission<'_>,
    attempt_order: u32,
    response_ct: String,
    recorded_at_unix_ms: i64,
) -> AuditArchiveBundle {
    let mut header_pairs: Vec<(&str, &str)> = sub
        .args
        .headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|vs| (k.as_str(), vs)))
        .collect();
    if let Some(ref req_headers) = sub.ctx.req.headers {
        for (k, v) in req_headers {
            header_pairs.push((k.as_str(), v.as_str()));
        }
    }
    let query = sub
        .ctx
        .req
        .query
        .as_ref()
        .and_then(|q| serde_urlencoded::to_string(q).ok())
        .unwrap_or_default();
    AuditArchiveBundle {
        request_id: sub.ctx.request_id.to_string(),
        tenant_id: sub.ctx.claims.tenant_id.to_string(),
        product_id: sub.ctx.req.product_id.to_string(),
        attempt_order,
        method: sub.ctx.req.method.clone(),
        path: sub.ctx.req.path.clone(),
        query,
        request_headers: sanitize_audit_headers(header_pairs),
        request_body: sub.req_body_bytes.to_vec(),
        request_body_sha256: sub.request_body_sha256.to_string(),
        status_code: sub.fetched.response.status,
        response_ct,
        response_headers: std::collections::BTreeMap::new(),
        response_body: sub.pure_resp_bytes.to_vec(),
        response_body_sha256: sub.response_body_sha256.to_string(),
        served_by: sub.fetched.served_by.as_str().to_string(),
        recorded_at_unix_ms,
        attachments_manifest: Vec::new(),
    }
}

fn resolve_snapshot_and_audit_encryption(
    raw_policy_encryption: &str,
    scope_key: &str,
) -> (VaultEncryptionMode, VaultEncryptionMode) {
    let parsed = VaultEncryptionMode::parse(raw_policy_encryption)
        .unwrap_or(VaultEncryptionMode::TenantSealed);
    let snapshot_encryption =
        if parsed == VaultEncryptionMode::PlatformSealed && scope_key != "__shared__" {
            VaultEncryptionMode::TenantSealed
        } else {
            parsed
        };
    let audit_encryption = match snapshot_encryption {
        VaultEncryptionMode::Plain => VaultEncryptionMode::Plain,
        VaultEncryptionMode::TenantSealed | VaultEncryptionMode::PlatformSealed => {
            VaultEncryptionMode::TenantSealed
        }
    };
    (snapshot_encryption, audit_encryption)
}

fn enqueue_payload_archive(sub: &ArchiveSubmission<'_>) -> (bool, String) {
    let policy = &sub.args.tenant_product_detail.config.cbpro;
    if policy.vault_capture_mode.trim() == "off" {
        return (false, String::new());
    }
    let Some(ref producer) = sub.ctx.state.proxy_state.payload_archive else {
        return (false, String::new());
    };

    let now = chrono::Utc::now();
    let utc_yyyymmdd = now.format("%Y%m%d").to_string();
    let now_ms = now.timestamp_millis();
    let attempt_order = sub
        .fetched
        .upstream_route
        .as_ref()
        .map_or(0, |r| r.attempt_order);

    let (vault_encryption, audit_encryption) =
        resolve_snapshot_and_audit_encryption(&policy.vault_encryption, sub.scope_key);
    let response_ct = sub
        .fetched
        .response
        .content_type
        .clone()
        .unwrap_or_else(|| "application/json".to_string());
    let snapshot = build_snapshot_capture_spec(sub, vault_encryption, &response_ct, now_ms);

    let total_payload_len = sub
        .req_body_bytes
        .len()
        .saturating_add(sub.pure_resp_bytes.len());
    if total_payload_len <= FULL_AUDIT_PAYLOAD_LIMIT_BYTES {
        let payload_key = build_audit_object_key(
            &sub.ctx.claims.tenant_id,
            &sub.ctx.req.product_id,
            &utc_yyyymmdd,
            sub.ctx.request_id,
            attempt_order,
        );
        let bundle = build_audit_bundle(sub, attempt_order, response_ct, now_ms);
        let event = PayloadArchiveEvent::FullAudit {
            tenant_id: sub.ctx.claims.tenant_id.to_string(),
            payload_key: payload_key.clone(),
            audit_encryption,
            bundle: Box::new(bundle),
            snapshot,
        };
        if producer.try_enqueue(&event) {
            return (true, payload_key);
        }
        return (false, String::new());
    }
    if let Some(spec) = snapshot
        && sub.pure_resp_bytes.len() <= SNAPSHOT_ONLY_RESP_LIMIT_BYTES
    {
        let event = PayloadArchiveEvent::SnapshotOnly {
            snapshot: spec,
            response_body: sub.pure_resp_bytes.to_vec(),
        };
        let _ = producer.try_enqueue(&event);
    }
    (false, String::new())
}

async fn apply_outbound_pdf_or_fallback(
    ctx: &HandlerCtx<'_>,
    args: &mut LivePipelineArgs<'_>,
    fetched: &mut FetchedResponse,
    scope_key: &str,
    biz_fingerprint: &str,
    is_encrypted_tenant: bool,
    cache_key: String,
) -> Result<(Vec<u8>, String, usize), ProxyError> {
    let cbpro_policy = &args.tenant_product_detail.config.cbpro;
    let pure_resp_bytes = extract_pure_business_bytes(&fetched.response.body);
    let response_body_sha256 = sha256_hex(&pure_resp_bytes);

    if !(200..300).contains(&fetched.response.status)
        || fetched.pdf_object_key.is_none()
        || cbpro_policy.pdf_cache_url_jsonpath.is_none()
    {
        return Ok((
            pure_resp_bytes,
            response_body_sha256,
            IDEMPOTENCY_COMPLETED_TTL_SECS,
        ));
    }

    if let Ok(maybe_ttl) = try_rewrite_outbound_pdf(ctx, args, fetched, scope_key, biz_fingerprint)
    {
        return Ok((
            pure_resp_bytes,
            response_body_sha256,
            maybe_ttl.unwrap_or(IDEMPOTENCY_COMPLETED_TTL_SECS),
        ));
    }

    if fetched.served_by == ServedBy::CbproFallback {
        tracing::warn!(
            request_id = %ctx.request_id,
            product_id = %ctx.req.product_id,
            "Outbound PDF shortlink rewrite failed on CBPro fallback snapshot; failing closed without re-running dead upstreams"
        );
        return Err(ProxyError::NoHealthyUpstream(
            "Fallback PDF shortlink rewrite unavailable".to_string(),
        ));
    }

    let live_fetched = execute_live_upstream_only(
        ctx,
        args.tenant_product_detail,
        is_encrypted_tenant,
        scope_key,
        biz_fingerprint,
        cache_key,
        args.trace_context,
    )
    .await?;
    *fetched = live_fetched;
    args.timing.cbpro_sim_delay_us = 0;
    args.timing.upstream_us = mazbri_core::num::micros_u64(fetched.response.upstream_wire_duration);
    solidify_proxy_body(&mut fetched.response.body);
    let live_resp_bytes = extract_pure_business_bytes(&fetched.response.body);
    let live_resp_sha256 = sha256_hex(&live_resp_bytes);
    Ok((
        live_resp_bytes,
        live_resp_sha256,
        IDEMPOTENCY_COMPLETED_TTL_SECS,
    ))
}

struct EncryptArchiveMeta<'a> {
    scope_key: String,
    biz_fingerprint: String,
    req_body_bytes: &'a [u8],
    request_body_sha256: String,
    pure_resp_bytes: &'a [u8],
    response_body_sha256: String,
    idempotency_ttl_secs: usize,
}

async fn encrypt_archive_and_finalize(
    ctx: &HandlerCtx<'_>,
    mut args: LivePipelineArgs<'_>,
    fetched: &FetchedResponse,
    serialized: SerializedProxyResponse,
    response_error: Option<String>,
    cache_allowed: bool,
    meta: EncryptArchiveMeta<'_>,
) -> Result<Response, ProxyError> {
    let EncryptArchiveMeta {
        scope_key,
        biz_fingerprint,
        req_body_bytes,
        request_body_sha256,
        pure_resp_bytes,
        response_body_sha256,
        idempotency_ttl_secs,
    } = meta;
    let encrypted_response = match encrypt_stage(
        ctx,
        args.tenant_uuid,
        args.crypto_profile,
        args.tenant_key,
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
    let (payload_stored, payload_key) = enqueue_payload_archive(&ArchiveSubmission {
        ctx,
        args: &args,
        fetched,
        scope_key: &scope_key,
        biz_fingerprint: &biz_fingerprint,
        req_body_bytes,
        request_body_sha256: &request_body_sha256,
        pure_resp_bytes,
        response_body_sha256: &response_body_sha256,
    });
    finalize_live_response(FinalizeLiveResponseArgs {
        ctx,
        args,
        fetched,
        serialized,
        response_error,
        encrypted_response,
        cache_allowed,
        archive_meta: FinalizeArchiveMeta {
            payload_key,
            biz_fingerprint,
            request_body_sha256,
            response_body_sha256,
            payload_stored,
            idempotency_ttl_secs,
        },
    })
    .await
}

struct PreparedLiveUpstream {
    fetched: FetchedResponse,
    scope_key: String,
    biz_fingerprint: String,
    cache_allowed: bool,
    cache_key: String,
    is_encrypted_tenant: bool,
}

async fn prepare_and_dispatch_live_upstream(
    ctx: &HandlerCtx<'_>,
    args: &mut LivePipelineArgs<'_>,
) -> Result<PreparedLiveUpstream, ProxyError> {
    let fallback_enabled =
        args.tenant_product_detail.cb_pro_enabled && args.tenant_product_detail.cb_pro_fallback;
    let enc_mode = args.crypto_profile.encryption_mode();
    let is_encrypted_tenant = enc_mode != "none";
    let (cache_allowed, cache_key) = run_route_match_stage(
        ctx,
        args.tenant_uuid,
        is_encrypted_tenant,
        args.tenant_product_detail,
        args.timing,
    );
    let cbpro_policy = &args.tenant_product_detail.config.cbpro;
    let (scope_key, biz_fingerprint) = if args.tenant_product_detail.cb_pro_enabled
        || cbpro_policy.vault_capture_mode.trim() != "off"
    {
        resolve_cbpro_scope_and_fingerprint(
            &ctx.state.proxy_state,
            ctx.claims,
            ctx.req,
            cbpro_policy,
            is_encrypted_tenant,
        )
    } else {
        (String::new(), String::new())
    };
    let breaker_thresholds =
        super::execution::ProductBreakerThresholds::from_detail(args.tenant_product_detail);
    let fetched = match run_upstream_stage(
        ctx,
        UpstreamStageArgs {
            tenant_uuid: args.tenant_uuid,
            encryption_mode: enc_mode,
            fallback_enabled,
            tenant_product_detail: args.tenant_product_detail,
            scope_key: &scope_key,
            biz_fingerprint: &biz_fingerprint,
            breaker_thresholds,
            cache_allowed,
            cache_key: cache_key.clone(),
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
    Ok(PreparedLiveUpstream {
        fetched,
        scope_key,
        biz_fingerprint,
        cache_allowed,
        cache_key,
        is_encrypted_tenant,
    })
}

async fn execute_live_gateway_pipeline(
    ctx: &HandlerCtx<'_>,
    mut args: LivePipelineArgs<'_>,
) -> Result<Response, ProxyError> {
    let PreparedLiveUpstream {
        mut fetched,
        scope_key,
        biz_fingerprint,
        cache_allowed,
        cache_key,
        is_encrypted_tenant,
    } = prepare_and_dispatch_live_upstream(ctx, &mut args).await?;

    solidify_proxy_body(&mut fetched.response.body);
    let req_body_bytes = ctx
        .req
        .body
        .as_ref()
        .map_or(&[][..], |b| b.as_raw_json_str().as_bytes());
    let request_body_sha256 = sha256_hex(req_body_bytes);

    let (mut pure_resp_bytes, mut response_body_sha256, idempotency_ttl_secs) =
        match apply_outbound_pdf_or_fallback(
            ctx,
            &mut args,
            &mut fetched,
            &scope_key,
            &biz_fingerprint,
            is_encrypted_tenant,
            cache_key,
        )
        .await
        {
            Ok(triple) => triple,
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
    if !(200..300).contains(&status) && pure_resp_bytes.is_empty() {
        pure_resp_bytes = serialized.bytes.clone();
        response_body_sha256 = sha256_hex(&pure_resp_bytes);
    }

    record_bandwidth(
        ctx,
        args.timing,
        args.tenant_uuid,
        args.request_size,
        &serialized,
        &fetched,
    );
    encrypt_archive_and_finalize(
        ctx,
        args,
        &fetched,
        serialized,
        response_error,
        cache_allowed,
        EncryptArchiveMeta {
            scope_key,
            biz_fingerprint,
            req_body_bytes,
            request_body_sha256,
            pure_resp_bytes: &pure_resp_bytes,
            response_body_sha256,
            idempotency_ttl_secs,
        },
    )
    .await
}

struct FinalizeArchiveMeta {
    payload_key: String,
    biz_fingerprint: String,
    request_body_sha256: String,
    response_body_sha256: String,
    payload_stored: bool,
    idempotency_ttl_secs: usize,
}

struct FinalizeLiveResponseArgs<'a> {
    ctx: &'a HandlerCtx<'a>,
    args: LivePipelineArgs<'a>,
    fetched: &'a FetchedResponse,
    serialized: SerializedProxyResponse,
    response_error: Option<String>,
    encrypted_response: Option<TransportEnvelope>,
    cache_allowed: bool,
    archive_meta: FinalizeArchiveMeta,
}

async fn finalize_live_response(fin: FinalizeLiveResponseArgs<'_>) -> Result<Response, ProxyError> {
    let FinalizeLiveResponseArgs {
        ctx,
        mut args,
        fetched,
        serialized,
        response_error,
        encrypted_response,
        cache_allowed,
        archive_meta,
    } = fin;
    let status = fetched.response.status;
    let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let enc_mode = args.crypto_profile.encryption_mode();
    spawn_cache_populate(
        ctx,
        args.tenant_uuid,
        enc_mode,
        fetched,
        cache_allowed,
        args.trace_context,
    );
    let idempotency_epoch_id = settle_idempotency_guard(SettleIdempotencyArgs {
        idem_guard: args.idem_guard,
        status,
        serialized: &serialized,
        served_by: fetched.served_by,
        encryption_mode: enc_mode,
        response_body_sha256: archive_meta.response_body_sha256.clone(),
        biz_fingerprint: archive_meta.biz_fingerprint.clone(),
        ttl_secs: archive_meta.idempotency_ttl_secs,
    })
    .await;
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
            balance_guard: &mut args.balance_guard,
            payload_key: archive_meta.payload_key,
            biz_fingerprint: archive_meta.biz_fingerprint,
            request_body_sha256: archive_meta.request_body_sha256,
            response_body_sha256: archive_meta.response_body_sha256,
            payload_stored: archive_meta.payload_stored,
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
    use std::time::Duration;

    fn sample_claims(tenant_id: &str) -> MazbriClaims {
        MazbriClaims {
            sub: tenant_id.to_string(),
            exp: 9_999_999_999,
            iat: 1_700_000_000,
            iss: "mazbri.com".to_string(),
            jti: Uuid::new_v4().to_string(),
            tenant_id: tenant_id.into(),
            tenant_code: "T-001".into(),
            tenant_name: "Demo".to_string(),
            api_key_id: Uuid::new_v4().to_string().into(),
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
            supplier_id: Uuid::new_v4().to_string().into(),
            supplier_code: "SUP1".into(),
            channel_id: Uuid::new_v4().to_string().into(),
            channel_code: "CH1".into(),
            upstream_url: "https://upstream.example.com".into(),
            route_template: "/v1/op".into(),
            attempt_order: 1,
            upstream_mode: "http_json".into(),
            contract_id: "".into(),
            cost_price: "0.025000".into(),
        };
        let make_fetched = |served_by: ServedBy| FetchedResponse {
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
            served_by,
            pdf_object_key: None,
            cache_key: String::new(),
            cache_lookup_us: 0,
            cbpro_sim_delay_us: 0,
        };
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(ServedBy::Upstream)),
            "0.025000"
        );
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(ServedBy::ResponseCache)),
            "0"
        );
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(ServedBy::CbproInline)),
            "0"
        );
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(ServedBy::CbproVault)),
            "0"
        );
        assert_eq!(
            post_commit::upstream_cost(&make_fetched(ServedBy::CbproFallback)),
            "0"
        );
    }

    #[test]
    fn platform_sealed_coerces_to_tenant_sealed_for_non_shared_scope() {
        let (snap_shared, audit_shared) =
            resolve_snapshot_and_audit_encryption("platform_sealed", "__shared__");
        assert_eq!(snap_shared, VaultEncryptionMode::PlatformSealed);
        assert_eq!(audit_shared, VaultEncryptionMode::TenantSealed);

        let (snap_tenant, audit_tenant) =
            resolve_snapshot_and_audit_encryption("platform_sealed", "tenant-uuid-123");
        assert_eq!(snap_tenant, VaultEncryptionMode::TenantSealed);
        assert_eq!(audit_tenant, VaultEncryptionMode::TenantSealed);

        let (snap_plain, audit_plain) =
            resolve_snapshot_and_audit_encryption("plain", "tenant-uuid-123");
        assert_eq!(snap_plain, VaultEncryptionMode::Plain);
        assert_eq!(audit_plain, VaultEncryptionMode::Plain);
    }

    fn test_managed_cert() -> mazbri_tls::ManagedCertificate {
        static CERT: std::sync::OnceLock<mazbri_tls::ManagedCertificate> =
            std::sync::OnceLock::new();
        CERT.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("mazbri-gw-test-cert-{}", Uuid::now_v7()));
            std::fs::create_dir_all(&dir).expect("mkdir");
            let key_path = dir.join("key.pem");
            let cert_path = dir.join("cert.pem");
            let out = std::process::Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:P-256",
                    "-nodes",
                    "-subj",
                    "/CN=mazbri-gateway",
                    "-days",
                    "7",
                    "-keyout",
                    key_path.to_str().expect("key path"),
                    "-out",
                    cert_path.to_str().expect("cert path"),
                ])
                .output()
                .expect("run openssl");
            assert!(
                out.status.success(),
                "openssl failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let cert_pem = std::fs::read_to_string(&cert_path).expect("read cert");
            let key_pem = std::fs::read_to_string(&key_path).expect("read key");
            let _ = std::fs::remove_dir_all(&dir);
            let now = chrono::Utc::now();
            mazbri_tls::ManagedCertificate {
                id: Uuid::now_v7(),
                subject: "mazbri-gateway".to_string(),
                cert_pem: cert_pem.clone(),
                key_pem: zeroize::Zeroizing::new(key_pem),
                ca_cert_pem: cert_pem,
                issued_at: now - chrono::TimeDelta::days(1),
                expires_at: now + chrono::TimeDelta::days(7),
                updated_at: now,
            }
        })
        .clone()
    }

    struct TestGatewayDeps {
        db: Arc<sqlx::PgPool>,
        redis: mazbri_core::redis::RedisClient,
        crypto_state: crate::crypto::TenantCryptoState,
        tarpc_pool: crate::tarpc_client::TarpcClientPool,
        upstream_http2_pool: crate::http2_upstream_client::UpstreamHttp2ClientPool,
        services_config: crate::config::ServicesConfig,
        jwt_keyring: Arc<arc_swap::ArcSwap<crate::auth::JwtHs256Keyring>>,
        tenant_security: crate::auth::TenantStatusAndWhitelistCache,
        auth_service: Arc<crate::auth::AuthService>,
    }

    fn build_test_gateway_deps() -> TestGatewayDeps {
        let db = Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy("postgres://u:p@127.0.0.1:1/mazbri")
                .expect("lazy pg"),
        );
        let redis = mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1")
            .expect("unconnected redis");
        let kr = mazbri_core::RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x55u8; 32])],
        )
        .expect("keyring");
        let crypto_state =
            crate::crypto::TenantCryptoState::for_test_with_keyring(redis.clone(), kr);
        let cert = test_managed_cert();
        let cert_handle = mazbri_tls::ManagedCertHandle::from_certificate(cert.clone());
        let tls_cfg = mazbri_tls::TlsConfig {
            service_identity: "mazbri-gateway".into(),
            verify_peer: false,
            ..mazbri_tls::TlsConfig::default()
        };
        let tarpc_pool = crate::tarpc_client::TarpcClientPool::new_with_cert_handle(
            &cert.ca_cert_pem,
            &cert_handle,
            &tls_cfg,
            &crate::config::TarpcConfig::default(),
            1_000,
        )
        .expect("tarpc pool");
        let upstream_http2_pool =
            crate::http2_upstream_client::UpstreamHttp2ClientPool::new(&cert, 60);
        let services_config = crate::config::ServicesConfig {
            auth: "https://127.0.0.1:1".into(),
            ratelimit: "https://127.0.0.1:1".into(),
            cache: "https://127.0.0.1:1".into(),
            billing: "https://127.0.0.1:1".into(),
            cbpro: None,
            cbpro_ext: None,
            bypass: None,
        };
        let jwt_keyring = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::auth::JwtHs256Keyring::new("k1", "secret-key"),
        ));
        let tenant_security = crate::auth::TenantStatusAndWhitelistCache::new(Arc::clone(&db));
        let auth_service = Arc::new(crate::auth::AuthService::new(
            crate::auth::service::AuthServiceInit {
                keyring: Arc::clone(&jwt_keyring),
                token_expiration_secs: 3600,
                token_rate_limit_qps: 0,
                token_rate_limit_burst: 0,
                tarpc_pool: tarpc_pool.clone(),
                auth_endpoint: services_config.auth.clone(),
                db: Arc::clone(&db),
                tenant_security: tenant_security.clone(),
            },
        ));
        TestGatewayDeps {
            db,
            redis,
            crypto_state,
            tarpc_pool,
            upstream_http2_pool,
            services_config,
            jwt_keyring,
            tenant_security,
            auth_service,
        }
    }

    fn build_test_app_state(
        payload_archive: Option<crate::gateway::payload_archive::PayloadArchiveProducer>,
        payload_files: Option<crate::config::PayloadFilesConfig>,
    ) -> AppState {
        let deps = build_test_gateway_deps();
        let keyring_provider = deps.crypto_state.keyring_provider().clone();
        let product_service = Arc::new(mazbri_product::ProductService::new(
            (*deps.db).clone(),
            mazbri_product::ProductConfig::default(),
            None,
        ));
        let route_engine = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::route_source::GatewayRouteEngine::default(),
        ));
        let proxy_state = crate::gateway::ProxyState {
            service_name: Arc::from("mazbri-gateway"),
            product_service,
            circuit_breakers: moka::sync::Cache::new(16),
            circuit_breaker_config: crate::config::CircuitBreakerCacheConfig::default(),
            tarpc_pool: deps.tarpc_pool,
            upstream_http2_pool: deps.upstream_http2_pool,
            ratelimit_endpoint: deps.services_config.ratelimit.clone(),
            cbpro_client: None,
            cbpro_ext_client: None,
            cbpro_runtime_decision_cache: moka::sync::Cache::new(16),
            cbpro_observation_tx: None,
            route_engine,
            db: deps.db,
            redis: deps.redis.clone(),
            idempotency: crate::gateway::idempotency::IdempotencyManager::new(
                deps.redis.clone(),
                deps.crypto_state.clone(),
            ),
            local_ratelimiter: Arc::new(crate::ratelimit::LocalRateLimitEngine::new(
                "mazbri-gateway",
            )),
            channel_ratelimiter: Arc::new(crate::ratelimit::ChannelRateLimitEngine::new(
                crate::config::ChannelRateLimitConfig {
                    enabled: false,
                    default_mode: crate::config::ChannelRateLimitMode::Reject,
                    max_wait_ms: 100,
                    max_queue_depth: 10,
                    burst_multiplier: 1.0,
                    bucket_idle_ttl_secs: 60,
                },
            )),
            crypto_state: deps.crypto_state,
            keyring_provider,
            payload_vault: None,
            payload_archive,
            singleflight: crate::gateway::singleflight::SingleflightCoordinator::new(deps.redis),
            pdf_download_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            payload_files,
            services_config: deps.services_config,
            fallback_store_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            cache_populate_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            access_log_tx: None,
        };
        AppState {
            proxy_state,
            auth_state: crate::auth::AuthState::new(deps.jwt_keyring),
            auth_service: deps.auth_service,
            tenant_security: deps.tenant_security,
            ip_extractor: Arc::new(
                mazbri_core::TrustedProxyIpExtractor::parse::<&str>(&[]).expect("ip extractor"),
            ),
            billing_state: None,
            billing_db_independent: false,
            balance_check_enabled: false,
            usage_record_enabled: false,
            balance_cache: None,
            balance_check_timeout_ms: 200,
            balance_check_failure_mode: crate::router::BalanceFailureMode::FailOpen,
            service_health_cache: None,
            admin_state: None,
            usage_event_producer: None,
        }
    }

    fn test_product_detail(pdf_path: Option<&str>) -> TenantProductDetail {
        TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: "8000000001".to_string(),
            product_name: "Demo".to_string(),
            description: None,
            timeout_secs: 10,
            enabled: true,
            cb_pro_enabled: true,
            cb_failure_threshold: 5,
            cb_success_threshold: 2,
            cb_cooldown_secs: 30,
            unit_price: "0.01".to_string(),
            currency: "CNY".to_string(),
            cb_pro_fallback: false,
            config: mazbri_product::model::TenantProductConfig {
                cbpro: mazbri_product::model::CBProPolicyConfig {
                    mode: "cost_saving".to_string(),
                    base_ttl_secs: 300,
                    vault_capture_mode: "audit_and_cbpro".to_string(),
                    vault_encryption: "tenant_sealed".to_string(),
                    pdf_cache_url_jsonpath: pdf_path.map(str::to_string),
                    ..mazbri_product::model::CBProPolicyConfig::default()
                },
                ..mazbri_product::model::TenantProductConfig::default()
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    struct RecordingArchiveSink {
        count: std::sync::atomic::AtomicUsize,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait::async_trait]
    impl crate::gateway::payload_archive::ArchiveBatchSink for RecordingArchiveSink {
        async fn send_batch(
            &self,
            batch: Vec<crate::gateway::payload_archive::QueuedArchiveItem>,
        ) -> Result<(), String> {
            self.count
                .fetch_add(batch.len(), std::sync::atomic::Ordering::SeqCst);
            if let Some(ref notify) = self.gate {
                notify.notified().await;
            }
            Ok(())
        }
    }

    fn test_archive_cfg(
        max_queue_items: usize,
        max_queue_bytes: usize,
    ) -> crate::config::GatewayArchiveConfig {
        crate::config::GatewayArchiveConfig {
            brokers: vec!["127.0.0.1:9092".to_string()],
            topic: "mazbri-payload-archive".to_string(),
            partitions: 1,
            sasl_mechanism: String::new(),
            username: String::new(),
            password: String::new(),
            max_queue_items,
            max_queue_bytes,
            batch_max_items: 16,
            batch_max_bytes: 8 * 1024 * 1024,
            linger_ms: 5,
        }
    }

    fn test_gateway_req() -> GatewayRequest {
        serde_json::from_value(serde_json::json!({
            "product_id": "8000000001",
            "method": "POST",
            "path": "/v1/report",
            "headers": {
                "Authorization": "Bearer raw-upstream-jwt",
                "X-Api-Key": "ak-secret-123"
            },
            "body": {"id": "123"}
        }))
        .expect("gateway req")
    }

    fn test_crypto_profile(tenant_uuid: Uuid) -> CachedTenantCryptoProfile {
        CachedTenantCryptoProfile::from_db(
            tenant_uuid,
            crate::crypto::TenantCryptoProfile {
                encryption_mode: "none".to_string(),
                suite: None,
                data_alg: None,
                mac_alg: None,
                require_signature: false,
                allow_insecure: true,
                nonce_ttl_seconds: 600,
                clock_skew_seconds: 300,
            },
        )
    }

    fn test_fetched_response(
        body: ProxyBody,
        body_bytes_len: u64,
        served_by: ServedBy,
        pdf_object_key: Option<&str>,
    ) -> FetchedResponse {
        FetchedResponse {
            response: UpstreamResponse {
                status: 200,
                body,
                error: String::new(),
                content_type: Some("application/json".to_string()),
                body_bytes_len,
                upstream_wire_duration: Duration::from_millis(5),
                upstream_request_id: "up-1".to_string(),
            },
            interaction_event_id: Uuid::now_v7(),
            upstream_route: None,
            served_by,
            pdf_object_key: pdf_object_key.map(str::to_string),
            cache_key: String::new(),
            cache_lookup_us: 0,
            cbpro_sim_delay_us: 0,
        }
    }

    fn test_live_pipeline_args<'a>(
        tenant_uuid: Uuid,
        detail: &'a TenantProductDetail,
        crypto_profile: &'a CachedTenantCryptoProfile,
        headers: &'a HeaderMap,
        trace_context: &'a TraceContext,
        timing: &'a mut GatewayRequestTiming,
    ) -> LivePipelineArgs<'a> {
        LivePipelineArgs {
            tenant_uuid,
            tenant_product_detail: detail,
            crypto_profile,
            tenant_key: None,
            http_path: "/api/v1/gateway",
            headers,
            source_ip: "127.0.0.1",
            user_agent: "test",
            trace_context,
            request_size: 16,
            timing,
            idem_guard: None,
            balance_guard: BalanceReservationGuard::none(tenant_uuid),
        }
    }

    fn submit_archive_case(
        ctx: &HandlerCtx<'_>,
        args: &LivePipelineArgs<'_>,
        fetched: &FetchedResponse,
        scope_key: &str,
        req_body_bytes: &[u8],
        pure_resp_bytes: &[u8],
    ) -> (bool, String) {
        let fp = "a".repeat(64);
        enqueue_payload_archive(&ArchiveSubmission {
            ctx,
            args,
            fetched,
            scope_key,
            biz_fingerprint: &fp,
            req_body_bytes,
            request_body_sha256: &sha256_hex(req_body_bytes),
            pure_resp_bytes,
            response_body_sha256: &sha256_hex(pure_resp_bytes),
        })
    }

    #[tokio::test]
    async fn enqueue_payload_archive_1mib_full_audit_vs_2mib_snapshot_only() {
        use std::sync::atomic::Ordering;

        let sink = Arc::new(RecordingArchiveSink {
            count: std::sync::atomic::AtomicUsize::new(0),
            gate: None,
        });
        let (producer, handle) =
            crate::gateway::payload_archive::PayloadArchiveProducer::spawn_with_sink(
                test_archive_cfg(32, 32 * 1024 * 1024),
                Arc::clone(&sink) as Arc<dyn crate::gateway::payload_archive::ArchiveBatchSink>,
            );

        let tenant_uuid = Uuid::now_v7();
        let tenant_str = tenant_uuid.to_string();
        let state = build_test_app_state(Some(producer), None);
        let claims = sample_claims(&tenant_str);
        let req = test_gateway_req();
        let detail = test_product_detail(None);
        let crypto_profile = test_crypto_profile(tenant_uuid);
        let headers = HeaderMap::new();
        let trace_context = TraceContext::current();
        let mut timing = GatewayRequestTiming::new(std::time::Instant::now());
        let fetched = test_fetched_response(ProxyBody::Empty, 0, ServedBy::Upstream, None);
        let ctx = HandlerCtx {
            state: &state,
            claims: &claims,
            req: &req,
            request_id: "req-archive-1",
        };
        let args = test_live_pipeline_args(
            tenant_uuid,
            &detail,
            &crypto_profile,
            &headers,
            &trace_context,
            &mut timing,
        );

        // 1. Exact 1 MiB (FULL_AUDIT_PAYLOAD_LIMIT_BYTES) -> FullAudit enqueued, payload_stored = true.
        let req_100 = vec![b'r'; 100];
        let resp_at_1m = vec![b'p'; FULL_AUDIT_PAYLOAD_LIMIT_BYTES - 100];
        let (stored_1m, key_1m) =
            submit_archive_case(&ctx, &args, &fetched, &tenant_str, &req_100, &resp_at_1m);
        assert!(stored_1m, "exact 1 MiB must trigger FullAudit");
        assert!(key_1m.starts_with(&format!("v1/audit/{tenant_str}/")));

        // 2. 1 MiB + 1 -> degrades to SnapshotOnly (payload_stored = false, SnapshotOnly enqueued).
        let resp_over_1m = vec![b'p'; FULL_AUDIT_PAYLOAD_LIMIT_BYTES - 100 + 1];
        let (stored_over_1m, key_over_1m) =
            submit_archive_case(&ctx, &args, &fetched, &tenant_str, &req_100, &resp_over_1m);
        assert!(!stored_over_1m);
        assert_eq!(key_over_1m, "");

        // 3. Exact 2 MiB response (SNAPSHOT_ONLY_RESP_LIMIT_BYTES) -> SnapshotOnly enqueued.
        let resp_at_2m = vec![b'q'; SNAPSHOT_ONLY_RESP_LIMIT_BYTES];
        let (stored_2m, key_2m) =
            submit_archive_case(&ctx, &args, &fetched, &tenant_str, &[], &resp_at_2m);
        assert!(!stored_2m);
        assert_eq!(key_2m, "");

        // 4. 2 MiB + 1 response -> exceeds SNAPSHOT_ONLY_RESP_LIMIT_BYTES, nothing enqueued.
        let resp_over_2m = vec![b'q'; SNAPSHOT_ONLY_RESP_LIMIT_BYTES + 1];
        let (stored_over_2m, key_over_2m) =
            submit_archive_case(&ctx, &args, &fetched, &tenant_str, &[], &resp_over_2m);
        assert!(!stored_over_2m);
        assert_eq!(key_over_2m, "");

        handle.shutdown_and_drain(Duration::from_secs(2)).await;
        // Exactly 3 items enqueued: 1 FullAudit (<=1 MiB) + 2 SnapshotOnly (1 MiB+1 and 2 MiB), 0 for 2 MiB+1.
        assert_eq!(sink.count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn enqueue_payload_archive_queue_full_fallback() {
        let tenant_uuid = Uuid::now_v7();
        let tenant_str = tenant_uuid.to_string();
        let claims = sample_claims(&tenant_str);
        let req = test_gateway_req();
        let detail = test_product_detail(None);
        let crypto_profile = test_crypto_profile(tenant_uuid);
        let headers = HeaderMap::new();
        let trace_context = TraceContext::current();
        let fetched = test_fetched_response(ProxyBody::Empty, 0, ServedBy::Upstream, None);

        // Queue-full fallback -> payload_stored = false without blocking.
        let tiny_sink = Arc::new(RecordingArchiveSink {
            count: std::sync::atomic::AtomicUsize::new(0),
            gate: None,
        });
        let (tiny_producer, tiny_handle) =
            crate::gateway::payload_archive::PayloadArchiveProducer::spawn_with_sink(
                test_archive_cfg(1, 1024),
                tiny_sink,
            );
        let tiny_state = build_test_app_state(Some(tiny_producer), None);
        let tiny_ctx = HandlerCtx {
            state: &tiny_state,
            claims: &claims,
            req: &req,
            request_id: "req-archive-full",
        };
        let mut tiny_timing = GatewayRequestTiming::new(std::time::Instant::now());
        let tiny_args = test_live_pipeline_args(
            tenant_uuid,
            &detail,
            &crypto_profile,
            &headers,
            &trace_context,
            &mut tiny_timing,
        );
        let req_100 = vec![b'r'; 100];
        let small_resp = vec![b'z'; 2048];
        let (stored_full, key_full) = submit_archive_case(
            &tiny_ctx,
            &tiny_args,
            &fetched,
            &tenant_str,
            &req_100,
            &small_resp,
        );
        assert!(
            !stored_full,
            "queue-full fallback must yield payload_stored=false"
        );
        assert_eq!(key_full, "");
        tiny_handle.shutdown_and_drain(Duration::from_secs(1)).await;
    }

    fn test_files_cfg() -> crate::config::PayloadFilesConfig {
        crate::config::PayloadFilesConfig {
            public_base_url: "https://gw.example.com".to_string(),
            file_token_secret: "0123456789abcdef0123456789abcdef".to_string(),
            previous_file_token_secret: None,
            max_concurrent_pdf_downloads: 4,
            token_ttl_secs: 900,
        }
    }

    fn assert_outbound_pdf_rewrite(
        ctx: &HandlerCtx<'_>,
        args: &LivePipelineArgs<'_>,
        fetched: &mut FetchedResponse,
        files_cfg: &crate::config::PayloadFilesConfig,
        fp: &str,
    ) {
        let ttl = try_rewrite_outbound_pdf(ctx, args, fetched, "__shared__", fp)
            .expect("rewrite ok")
            .expect("ttl present");
        assert_eq!(ttl, 900);

        let rewritten_bytes = extract_pure_business_bytes(&fetched.response.body);
        let rewritten_json: serde_json::Value =
            serde_json::from_slice(&rewritten_bytes).expect("rewritten json");
        let rewritten_url = rewritten_json["data"]["report_url"]
            .as_str()
            .expect("rewritten url");
        let suffix = rewritten_url
            .strip_prefix("https://gw.example.com/v1/files/")
            .expect("shortlink prefix");
        let verified = crate::gateway::files_download::verify_pdf_file_token(
            files_cfg,
            suffix,
            chrono::Utc::now().timestamp(),
        )
        .expect("valid signed token");
        assert_eq!(
            verified.pdf_object_key,
            "v1/reports/__shared__/8000000001/fp/pdf.mzpv"
        );
    }

    fn assert_audit_bundle_zero_token_invariant(
        ctx: &HandlerCtx<'_>,
        args: &LivePipelineArgs<'_>,
        fetched: &FetchedResponse,
        pure_resp_bytes: &[u8],
        fp: &str,
    ) {
        let req_bytes = ctx
            .req
            .body
            .as_ref()
            .map_or(&[][..], |b| b.as_raw_json_str().as_bytes());
        let bundle = build_audit_bundle(
            &ArchiveSubmission {
                ctx,
                args,
                fetched,
                scope_key: "__shared__",
                biz_fingerprint: fp,
                req_body_bytes: req_bytes,
                request_body_sha256: &sha256_hex(req_bytes),
                pure_resp_bytes,
                response_body_sha256: &sha256_hex(pure_resp_bytes),
            },
            1,
            "application/json".to_string(),
            1_767_225_600_000,
        );
        assert!(bundle.verify_hashes());
        let archived_resp = String::from_utf8_lossy(&bundle.response_body);
        assert!(archived_resp.contains("https://upstream.example.com/raw.pdf"));
        assert!(
            !archived_resp.contains("/v1/files/"),
            "audit bundle must never persist outbound PDF shortlink tokens"
        );
        assert_eq!(
            bundle
                .request_headers
                .get("authorization")
                .map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            bundle.request_headers.get("x-api-key").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            bundle.request_headers.get("cookie").map(String::as_str),
            Some("[REDACTED]")
        );
    }

    #[tokio::test]
    async fn try_rewrite_outbound_pdf_and_build_audit_bundle_zero_token_invariant() {
        let tenant_uuid = Uuid::now_v7();
        let tenant_str = tenant_uuid.to_string();
        let files_cfg = test_files_cfg();
        let state = build_test_app_state(None, Some(files_cfg.clone()));
        let claims = sample_claims(&tenant_str);
        let req = test_gateway_req();
        let detail = test_product_detail(Some("$.data.report_url"));
        let crypto_profile = test_crypto_profile(tenant_uuid);
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static("sid=super-secret-cookie"),
        );
        let trace_context = TraceContext::current();
        let mut timing = GatewayRequestTiming::new(std::time::Instant::now());

        let upstream_json =
            r#"{"code":0,"data":{"report_url":"https://upstream.example.com/raw.pdf"}}"#;
        let mut fetched = test_fetched_response(
            ProxyBody::ValidatedJsonRawStr(
                ValidatedJsonStr::try_parse(upstream_json.to_string()).expect("valid json"),
            ),
            u64::try_from(upstream_json.len()).unwrap_or(u64::MAX),
            ServedBy::CbproVault,
            Some("v1/reports/__shared__/8000000001/fp/pdf.mzpv"),
        );

        let ctx = HandlerCtx {
            state: &state,
            claims: &claims,
            req: &req,
            request_id: "req-pdf-1",
        };
        let args = test_live_pipeline_args(
            tenant_uuid,
            &detail,
            &crypto_profile,
            &headers,
            &trace_context,
            &mut timing,
        );

        // Capture pure_resp_bytes BEFORE outbound rewrite (same order as apply_outbound_pdf_or_fallback).
        let pure_resp_bytes = extract_pure_business_bytes(&fetched.response.body);
        let fp = "b".repeat(64);
        assert_outbound_pdf_rewrite(&ctx, &args, &mut fetched, &files_cfg, &fp);
        assert_audit_bundle_zero_token_invariant(&ctx, &args, &fetched, &pure_resp_bytes, &fp);
    }
}
