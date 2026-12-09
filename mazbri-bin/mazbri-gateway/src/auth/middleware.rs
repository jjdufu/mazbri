use super::claims::MazbriClaims;
use super::jwt_keys::SharedJwtKeyring;
use super::tenant_security::{ActualRequestBytes, TenantAccessError};
use crate::gateway::metrics::GATEWAY_JWT_KID_TOTAL;
use crate::gateway::validation::{GatewayRequest, GatewayRequestPayload, MAX_BODY_SIZE};
use crate::gateway::{GatewayHttpPath, GatewayRequestTiming};
use crate::ratelimit::{BandwidthPrepaid, LocalRateLimitDecision, LocalRateLimitInput};
use crate::router::AppState;
use axum::{
    body::{self, Body},
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{Validation, decode, decode_header};
use mazbri_auth::{
    AuthFailureReason, CredentialType, TenantContext, TokenRecorder, record_auth_failure,
};
use mazbri_core::crypto::transport::TransportEnvelope;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::rate_limited_log::RateLimitedLog;
use mazbri_core::{parse_trace_context, validate_tenant_id};
use std::net::SocketAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tracing::{Instrument as _, error, warn};

static UNTRUSTED_FORWARDED_HEADER_LOG: LazyLock<RateLimitedLog> =
    LazyLock::new(|| RateLimitedLog::new(Duration::from_secs(60)));

#[derive(Debug)]
pub enum JwtAuthError {
    InvalidToken,
    InvalidRequestBody,
    InsufficientScope,
    AccessDenied,
}

impl std::fmt::Display for JwtAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InsufficientScope => write!(f, "权限不足：缺少所需的接口调用作用域"),
            Self::AccessDenied => write!(f, "访问被拒绝"),
            Self::InvalidToken | Self::InvalidRequestBody => {
                write!(f, "Token 验证失败")
            }
        }
    }
}

impl IntoResponse for JwtAuthError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::InvalidRequestBody => StatusCode::BAD_REQUEST,
            Self::InsufficientScope | Self::AccessDenied => StatusCode::FORBIDDEN,
            Self::InvalidToken => StatusCode::UNAUTHORIZED,
        };
        let body = serde_json::json!({
            "success": false,
            "error": self.to_string(),
            "status": status.as_u16(),
        });
        let mut response = (status, axum::Json(body)).into_response();
        response
            .extensions_mut()
            .insert(crate::gateway::response::GatewayErrorCode(
                crate::gateway::response::status_error_code(status)
                    .0
                    .to_string(),
            ));
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static(
                    "Bearer realm=\"mazbri\", error=\"invalid_token\"",
                ),
            );
        }
        response
    }
}

#[derive(Clone)]
pub struct AuthState {
    pub keyring: SharedJwtKeyring,
}

#[derive(Debug, Clone)]
pub struct ProxyExecutionContext {
    pub api_endpoint: String,
}

impl AuthState {
    #[must_use]
    pub fn new(keyring: SharedJwtKeyring) -> Self {
        Self { keyring }
    }
}

/// 中间件的拒绝响应。只把 `Response` 装箱以缩小 `Result` 的 Err 体积，
/// `into_response` 原样取回内部响应，状态码、响应头和响应体都不变。
pub struct MiddlewareRejection(Box<Response>);

impl From<Response> for MiddlewareRejection {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl IntoResponse for MiddlewareRejection {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn record_jwt_kid(kid: &str, result: &'static str) {
    GATEWAY_JWT_KID_TOTAL
        .with_label_values(&[kid, result])
        .inc();
}

fn reject_jwt(reason: AuthFailureReason) -> Response {
    record_auth_failure(reason);
    JwtAuthError::InvalidToken.into_response()
}

const fn jwt_failure_reason(kind: &jsonwebtoken::errors::ErrorKind) -> AuthFailureReason {
    use jsonwebtoken::errors::ErrorKind as K;
    match kind {
        K::ExpiredSignature | K::ImmatureSignature => AuthFailureReason::Expired,
        K::InvalidSignature => AuthFailureReason::Signature,
        _ => AuthFailureReason::Invalid,
    }
}

/// 校验 `Authorization: Bearer <jwt>`（按 kid 取密钥），返回 claims 与 kid。
fn verify_bearer_jwt(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<(MazbriClaims, String), MiddlewareRejection> {
    let auth_header = headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| reject_jwt(AuthFailureReason::Missing))?;
    let token = auth_header
        .strip_prefix("Bearer ")
        .ok_or_else(|| reject_jwt(AuthFailureReason::Invalid))?;
    let header = decode_header(token).map_err(|_| {
        record_jwt_kid("missing", "reject");
        reject_jwt(AuthFailureReason::Invalid)
    })?;
    let kid = header.kid.ok_or_else(|| {
        record_jwt_kid("missing", "reject");
        reject_jwt(AuthFailureReason::Invalid)
    })?;
    let decoding_key = state
        .auth_state
        .keyring
        .load()
        .decoding_key(&kid)
        .ok_or_else(|| {
            record_jwt_kid("unknown", "unknown");
            reject_jwt(AuthFailureReason::Signature)
        })?;
    let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.set_issuer(&["mazbri.com"]);
    let claims = decode::<MazbriClaims>(token, &decoding_key, &validation)
        .map_err(|e| {
            warn!(error = %e, error_kind = ?e.kind(), kid = %kid, "JWT verification failed");
            record_jwt_kid(&kid, "reject");
            reject_jwt(jwt_failure_reason(e.kind()))
        })?
        .claims;
    record_jwt_kid(&kid, "ok");
    TokenRecorder::new("jwt").record_validated();
    Ok((claims, kid))
}

async fn enforce_gateway_tenant_security(
    state: &AppState,
    extensions: &axum::http::Extensions,
    claims: &MazbriClaims,
    tenant_uuid: uuid::Uuid,
    client_ip: Option<std::net::IpAddr>,
) -> Result<(), MiddlewareRejection> {
    let Err(access_err) = state
        .tenant_security
        .verify_tenant_and_ip(tenant_uuid, client_ip)
        .await
    else {
        return Ok(());
    };
    record_caller_rejection_scope(extensions, claims);
    match access_err {
        TenantAccessError::NotFound
        | TenantAccessError::Suspended
        | TenantAccessError::IpForbidden(_) => {
            warn!(
                tenant_id = %tenant_uuid,
                client_ip = ?client_ip,
                reason = ?access_err,
                "Gateway rejected request due to tenant status or IP whitelist"
            );
            Err(JwtAuthError::AccessDenied.into_response().into())
        }
        TenantAccessError::Internal(err) => {
            error!(
                tenant_id = %tenant_uuid,
                error = %err,
                "Gateway tenant security lookup failed (fail-closed)"
            );
            Err(crate::gateway::response::ProxyError::ServiceUnavailable(
                "Tenant security verification unavailable".to_string(),
            )
            .into_response()
            .into())
        }
    }
}

fn prepare_gateway_invoke_request(
    parts: &mut axum::http::request::Parts,
    claims: &MazbriClaims,
    tenant_context: TenantContext,
    body_bytes: &[u8],
) -> Result<(), MiddlewareRejection> {
    if !claims.can_invoke() {
        record_caller_rejection_scope_with_bytes(
            &parts.extensions,
            claims,
            Some(body_bytes.len() as u64),
        );
        warn!(
            tenant_id = %claims.tenant_id,
            scopes = ?claims.scopes,
            "Gateway invoke denied: JWT missing api:read/api:write scope"
        );
        return Err(JwtAuthError::InsufficientScope.into_response().into());
    }
    prepare_gateway_invoke_extensions(parts, claims, tenant_context, body_bytes)
}

struct AuthedRequest {
    started_at: Instant,
    request_id: String,
    claims: MazbriClaims,
    tenant_context: TenantContext,
    req: Request,
}

/// # Errors
///
/// 鉴权、租户活性/IP 白名单或请求体校验失败时返回拒绝响应。
pub async fn jwt_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, MiddlewareRejection> {
    let auth_span = tracing::info_span!("auth");
    let authed = match jwt_auth_stage(&state, req, &auth_span)
        .instrument(auth_span.clone())
        .await
    {
        Ok(authed) => {
            drop(auth_span);
            authed
        }
        Err(rejection) => {
            crate::gateway::stage_log::mark_stage_span_failed(&auth_span, "auth");
            drop(auth_span);
            return Err(rejection);
        }
    };
    let AuthedRequest {
        started_at,
        request_id,
        claims,
        tenant_context,
        req,
    } = authed;
    let (mut parts, body) = req.into_parts();
    let (body_bytes, client_body_read_us) = read_client_body_stage(
        &parts.extensions,
        &request_id,
        &claims.tenant_code,
        body,
        MAX_BODY_SIZE,
    )
    .await?;
    let mut timing = GatewayRequestTiming::new(started_at);
    timing.client_body_read_us = client_body_read_us;
    parts.extensions.insert(claims.clone());
    parts.extensions.insert(timing);
    parts
        .extensions
        .insert(ActualRequestBytes(body_bytes.len()));
    let path_and_query = parts.uri.path_and_query().map_or_else(
        || parts.uri.path().to_string(),
        |value| value.as_str().to_string(),
    );
    parts.extensions.insert(GatewayHttpPath(path_and_query));
    if parts.uri.path() == "/api/v1/gateway" {
        prepare_gateway_invoke_request(&mut parts, &claims, tenant_context, &body_bytes)?;
    } else {
        parts.extensions.insert(tenant_context);
    }
    Ok(next
        .run(Request::from_parts(parts, Body::from(body_bytes)))
        .await)
}

async fn jwt_auth_stage(
    state: &AppState,
    req: Request,
    auth_span: &tracing::Span,
) -> Result<AuthedRequest, MiddlewareRejection> {
    let started_at = Instant::now();
    let request_id = current_request_id(req.headers());
    mazbri_core::trace_spans::set_span_attr(auth_span, "request_id", request_id.clone());
    let peer_addr = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let client_ip = state.ip_extractor.extract(req.headers(), peer_addr);
    let (claims, _kid) = verify_bearer_jwt(state, req.headers())?;
    let tenant_uuid = validate_tenant_id(&claims.tenant_id).map_err(|err| {
        warn!(
            tenant_id = %claims.tenant_id,
            error = %err,
            "JWT rejected: invalid tenant_id UUID"
        );
        JwtAuthError::AccessDenied.into_response()
    })?;
    enforce_gateway_tenant_security(state, req.extensions(), &claims, tenant_uuid, client_ip)
        .await?;
    mazbri_core::trace_spans::set_span_attr(auth_span, "tenant_code", claims.tenant_code.clone());
    record_caller_rejection_scope(req.extensions(), &claims);

    let tenant_context = TenantContext::new(tenant_uuid, CredentialType::Jwt);
    Ok(AuthedRequest {
        started_at,
        request_id,
        claims,
        tenant_context,
        req,
    })
}

async fn read_client_body_stage(
    extensions: &axum::http::Extensions,
    request_id: &str,
    tenant_code: &str,
    body: Body,
    max_body_size: usize,
) -> Result<(axum::body::Bytes, u64), MiddlewareRejection> {
    let read_started = Instant::now();
    let read_span = tracing::info_span!(
        "client_body_read",
        request_id = %request_id,
        tenant_code = %tenant_code,
        body_bytes = tracing::field::Empty,
    );
    let read_result = body::to_bytes(body, max_body_size)
        .instrument(read_span.clone())
        .await;
    let client_body_read_us = mazbri_core::num::micros_u64(read_started.elapsed());
    if let Some(slot) = extensions.get::<crate::gateway::rejection_log::RejectionSlot>() {
        slot.set_client_body_read_us(client_body_read_us);
    }
    if let Ok(bytes) = read_result {
        read_span.record("body_bytes", bytes.len() as u64);
        drop(read_span);
        Ok((bytes, client_body_read_us))
    } else {
        crate::gateway::stage_log::mark_stage_span_failed(&read_span, "client_body_read");
        drop(read_span);
        Err(JwtAuthError::InvalidRequestBody.into_response().into())
    }
}

fn prepare_gateway_invoke_extensions(
    parts: &mut axum::http::request::Parts,
    claims: &MazbriClaims,
    ctx: TenantContext,
    body_bytes: &[u8],
) -> Result<(), MiddlewareRejection> {
    let payload = parse_gateway_request_payload(body_bytes).map_err(|err| {
        record_caller_rejection_scope_with_bytes(
            &parts.extensions,
            claims,
            Some(body_bytes.len() as u64),
        );
        err.into_response()
    })?;
    record_rejection_scope(&parts.extensions, claims, &payload, body_bytes.len() as u64);
    match &payload {
        GatewayRequestPayload::Plain(gateway_req) => {
            if !claims.can_invoke_method(&gateway_req.method) {
                warn!(
                    tenant_id = %claims.tenant_id,
                    method = %gateway_req.method,
                    scopes = ?claims.scopes,
                    "Gateway invoke denied: insufficient scope for method"
                );
                return Err(JwtAuthError::InsufficientScope.into_response().into());
            }
            parts
                .extensions
                .insert(ctx.with_product_id(gateway_req.product_id.clone()));
            parts.extensions.insert(ProxyExecutionContext {
                api_endpoint: gateway_req.path.clone(),
            });
        }
        GatewayRequestPayload::Encrypted(_) => {
            parts.extensions.insert(ctx);
            parts.extensions.insert(ProxyExecutionContext {
                api_endpoint: parts.uri.path().to_string(),
            });
        }
    }
    parts.extensions.insert(payload);
    Ok(())
}

fn require_tenant_context(req: &Request) -> Result<TenantContext, MiddlewareRejection> {
    req.extensions()
        .get::<TenantContext>()
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "success": false,
                    "error": "未找到租户上下文",
                    "status": StatusCode::UNAUTHORIZED.as_u16(),
                })),
            )
                .into_response()
                .into()
        })
}

/// # Errors
///
/// 触发限流时返回 `429` 拒绝响应。
pub async fn ratelimit_middleware(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Result<Response, MiddlewareRejection> {
    let tenant_context = require_tenant_context(&req)?;
    let api_endpoint = req.extensions().get::<ProxyExecutionContext>().map_or_else(
        || req.uri().path().to_string(),
        |ctx| ctx.api_endpoint.clone(),
    );
    let client_ip = state
        .ip_extractor
        .extract_or_unknown(req.headers(), Some(peer_addr));
    let request_id = current_request_id(req.headers());
    let request_bytes = req
        .extensions()
        .get::<ActualRequestBytes>()
        .map_or_else(|| content_length_header(req.headers()), |b| b.0 as u64);
    let stage_start = Instant::now();
    let mut timing = req
        .extensions()
        .get::<GatewayRequestTiming>()
        .cloned()
        .unwrap_or_else(|| GatewayRequestTiming::new(stage_start));
    let decision =
        state
            .proxy_state
            .local_ratelimiter
            .check_outer_admission(&LocalRateLimitInput {
                tenant_id: tenant_context.tenant_id,
                product_id: tenant_context.product_id.clone(),
                api_endpoint: api_endpoint.clone(),
                client_ip: client_ip.clone(),
                request_bytes,
            });
    timing.ratelimit_us = mazbri_core::num::micros_u64(stage_start.elapsed());
    match decision {
        LocalRateLimitDecision::Allow {
            degraded,
            prepaid_request_bytes,
            bandwidth_enabled,
            quota,
        } => {
            if degraded {
                let rl_span = tracing::info_span!(
                    "ratelimit",
                    request_id = %request_id,
                    degraded = "true",
                );
                if let Some(product_id) = tenant_context.product_id.as_deref() {
                    mazbri_core::trace_spans::set_span_attr(
                        &rl_span,
                        "product_id",
                        product_id.to_string(),
                    );
                }
                let _entered = rl_span.enter();
            }
            let prepaid = BandwidthPrepaid {
                prepaid_request_bytes,
                bandwidth_enabled,
            };
            timing.bandwidth_prepaid = Some(prepaid);
            req.extensions_mut().insert(timing);
            Ok(with_ratelimit_headers(next.run(req).await, quota))
        }
        LocalRateLimitDecision::Deny {
            retry_after_ms,
            reason,
            quota,
            ..
        } => {
            let rl_span = tracing::info_span!("ratelimit", request_id = %request_id);
            if let Some(product_id) = tenant_context.product_id.as_deref() {
                mazbri_core::trace_spans::set_span_attr(
                    &rl_span,
                    "product_id",
                    product_id.to_string(),
                );
            }
            if let Some(slot) = req
                .extensions()
                .get::<crate::gateway::rejection_log::RejectionSlot>()
            {
                slot.set_dependency_wait_us(timing.dependency_wait_us());
            }
            let rejection = build_ratelimit_deny_rejection(
                &rl_span,
                &state,
                &req,
                &tenant_context,
                &RateLimitDenyMeta {
                    peer_addr,
                    retry_after_ms,
                    reason: &reason,
                    quota,
                },
            );
            drop(rl_span);
            Err(rejection)
        }
    }
}

struct RateLimitDenyMeta<'a> {
    peer_addr: SocketAddr,
    retry_after_ms: u64,
    reason: &'a str,
    quota: Option<crate::ratelimit::QuotaState>,
}

fn build_ratelimit_deny_rejection(
    rl_span: &tracing::Span,
    state: &AppState,
    req: &Request,
    tenant_context: &TenantContext,
    deny: &RateLimitDenyMeta<'_>,
) -> MiddlewareRejection {
    if deny.reason == "client_ip_qps"
        && state
            .ip_extractor
            .has_untrusted_forwarded_header(req.headers(), Some(deny.peer_addr))
        && UNTRUSTED_FORWARDED_HEADER_LOG.allow(&deny.peer_addr.ip().to_string())
    {
        warn!(
            peer_ip = %deny.peer_addr.ip(),
            tenant_id = %tenant_context.tenant_id,
            "Client IP rate limit triggered on untrusted proxy peer carrying X-Forwarded-For/X-Real-IP; configure server.trusted_proxies if behind a reverse proxy"
        );
    }
    crate::gateway::stage_log::mark_stage_span_failed_with_code(
        rl_span,
        "ratelimit",
        "RATE_LIMIT_EXCEEDED",
    );
    rate_limit_error_response(
        i32::saturating_from((deny.retry_after_ms / 1000).max(1)),
        deny.reason,
        deny.quota,
    )
    .into()
}

fn content_length_header(headers: &axum::http::HeaderMap) -> u64 {
    headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn record_caller_rejection_scope(extensions: &axum::http::Extensions, claims: &MazbriClaims) {
    record_caller_rejection_scope_with_bytes(extensions, claims, None);
}

fn record_caller_rejection_scope_with_bytes(
    extensions: &axum::http::Extensions,
    claims: &MazbriClaims,
    request_bytes: Option<u64>,
) {
    let Some(slot) = extensions.get::<crate::gateway::rejection_log::RejectionSlot>() else {
        return;
    };
    slot.set(crate::gateway::rejection_log::RejectionScope {
        tenant_id: Some(claims.tenant_id.clone()),
        tenant_code: Some(claims.tenant_code.clone()),
        api_key_id: Some(claims.api_key_id.clone()).filter(|id| !id.is_empty()),
        product_id: None,
        method: None,
        path: None,
        request_bytes,
        dependency_wait_us: 0,
        client_body_read_us: 0,
    });
}

/// Hands caller and payload to the rejection access log (no-op outside its layer).
fn record_rejection_scope(
    extensions: &axum::http::Extensions,
    claims: &MazbriClaims,
    payload: &GatewayRequestPayload,
    request_bytes: u64,
) {
    let Some(slot) = extensions.get::<crate::gateway::rejection_log::RejectionSlot>() else {
        return;
    };
    let (product_id, method, path) = match payload {
        GatewayRequestPayload::Plain(req) => (
            Some(req.product_id.clone()),
            Some(req.method.clone()),
            Some(req.path.clone()),
        ),
        GatewayRequestPayload::Encrypted(_) => (None, None, None),
    };
    slot.set(crate::gateway::rejection_log::RejectionScope {
        tenant_id: Some(claims.tenant_id.clone()),
        tenant_code: Some(claims.tenant_code.clone()),
        api_key_id: Some(claims.api_key_id.clone()).filter(|id| !id.is_empty()),
        product_id,
        method,
        path,
        request_bytes: Some(request_bytes),
        dependency_wait_us: 0,
        client_body_read_us: 0,
    });
}

/// 按 IETF draft-ietf-httpapi-ratelimit-headers 回写租户请求配额。
fn with_ratelimit_headers(
    mut response: Response,
    quota: Option<crate::ratelimit::QuotaState>,
) -> Response {
    let Some(quota) = quota else {
        return response;
    };
    let headers = response.headers_mut();
    for (name, value) in [
        ("ratelimit-policy", quota.policy_header()),
        ("ratelimit", quota.ratelimit_header()),
    ] {
        if let Ok(value) = axum::http::HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
    response
}

pub(crate) fn rate_limit_error_response(
    retry_after: i32,
    reason: &str,
    quota: Option<crate::ratelimit::QuotaState>,
) -> Response {
    let error_message = if reason == "bandwidth" {
        "带宽超过限制"
    } else {
        "请求频率超过限制"
    };
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        [(
            "retry-after",
            axum::http::HeaderValue::from_str(&retry_after.to_string())
                .unwrap_or_else(|_| axum::http::HeaderValue::from_static("60")),
        )],
        axum::Json(serde_json::json!({
            "success": false,
            "error": error_message,
            "reason": reason,
            "retry_after": retry_after,
            "status": StatusCode::TOO_MANY_REQUESTS.as_u16(),
        })),
    )
        .into_response();
    response
        .extensions_mut()
        .insert(crate::gateway::response::GatewayErrorCode(
            "E4290".to_string(),
        ));
    with_ratelimit_headers(response, quota)
}

fn current_request_id(headers: &axum::http::HeaderMap) -> String {
    parse_trace_context(headers).request_id.to_string()
}

fn parse_gateway_request_payload(body_bytes: &[u8]) -> Result<GatewayRequestPayload, JwtAuthError> {
    let body_bytes = trim_leading_ascii_whitespace(body_bytes);
    if body_bytes.starts_with(br#"{"encrypted":"#)
        && let Ok(envelope) = serde_json::from_slice::<TransportEnvelope>(body_bytes)
    {
        return Ok(GatewayRequestPayload::Encrypted(envelope));
    }

    if let Ok(mut proxy_req) = serde_json::from_slice::<GatewayRequest>(body_bytes) {
        proxy_req.normalize();
        return Ok(GatewayRequestPayload::Plain(proxy_req));
    }

    if contains_subslice(body_bytes, br#""encrypted""#)
        && let Ok(envelope) = serde_json::from_slice::<TransportEnvelope>(body_bytes)
    {
        return Ok(GatewayRequestPayload::Encrypted(envelope));
    }

    Err(JwtAuthError::InvalidRequestBody)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

fn trim_leading_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use futures::stream;

    fn slow_chunked_body(chunks: Vec<(Duration, Result<Bytes, std::io::Error>)>) -> Body {
        let s = stream::unfold(chunks.into_iter(), |mut iter| async move {
            let (delay, item) = iter.next()?;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Some((item, iter))
        });
        Body::from_stream(s)
    }

    #[tokio::test]
    async fn slow_chunked_normal_body_separates_client_read_from_auth_and_internal() {
        let started_at = Instant::now();
        let auth_span = tracing::info_span!("auth");
        // Stage A finishes before body reading starts.
        let auth_elapsed_us = mazbri_core::num::micros_u64(started_at.elapsed());
        drop(auth_span);

        let mut extensions = axum::http::Extensions::new();
        let slot = crate::gateway::rejection_log::RejectionSlot::default();
        extensions.insert(slot);

        let body = slow_chunked_body(vec![
            (Duration::ZERO, Ok(Bytes::from_static(b"{\"product_id\":"))),
            (
                Duration::from_millis(50),
                Ok(Bytes::from_static(b"\"8000000001\"}")),
            ),
        ]);
        let (bytes, client_body_read_us) =
            read_client_body_stage(&extensions, "req-slow-ok", "T1", body, 1024)
                .await
                .ok()
                .expect("read ok");
        assert_eq!(&bytes[..], br#"{"product_id":"8000000001"}"#);
        assert!(
            auth_elapsed_us < 10_000,
            "auth span must not include body read delay: {auth_elapsed_us}us"
        );
        assert!(
            client_body_read_us >= 45_000,
            "expected >= 45_000us client read, got {client_body_read_us}us"
        );

        let duration_us = mazbri_core::num::micros_u64(started_at.elapsed());
        let internal_us = duration_us.saturating_sub(client_body_read_us.min(duration_us));
        assert!(
            internal_us < 10_000,
            "internal_us must exclude client body read wait: {internal_us}us"
        );
    }

    #[tokio::test]
    async fn slow_chunked_failed_body_records_client_read_us_and_survives_downstream_rejection() {
        let started_at = Instant::now();
        let mut extensions = axum::http::Extensions::new();
        let slot = crate::gateway::rejection_log::RejectionSlot::default();
        extensions.insert(slot.clone());

        // Stream fails after 50ms delay (simulating client disconnect or body over limit).
        let body = slow_chunked_body(vec![
            (Duration::ZERO, Ok(Bytes::from_static(b"partial-"))),
            (
                Duration::from_millis(50),
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "client disconnected",
                )),
            ),
        ]);
        let err = read_client_body_stage(&extensions, "req-slow-err", "T2", body, 1024)
            .await
            .expect_err("must fail");
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Overwrite scope as downstream 403/429 paths do; recorded client_body_read_us must survive.
        let claims = MazbriClaims {
            sub: "u1".into(),
            exp: 0,
            iat: 0,
            iss: "mazbri.com".into(),
            jti: "jti-1".into(),
            tenant_id: uuid::Uuid::now_v7().to_string(),
            tenant_code: "T2".into(),
            tenant_name: "Tenant 2".into(),
            api_key_id: "k1".into(),
            account_type: super::super::claims::AccountType::Standard,
            scopes: vec!["api:write".into()],
        };
        record_caller_rejection_scope_with_bytes(&extensions, &claims, Some(8));
        let duration_us = mazbri_core::num::micros_u64(started_at.elapsed());
        let (read_us, wire_us, internal_us) =
            crate::gateway::rejection_log::compute_rejection_timing(
                duration_us,
                0,
                slot.peek_client_body_read_us(),
            );
        assert!(read_us >= 45_000, "got {read_us}us");
        assert_eq!(wire_us, 0);
        assert!(internal_us < 10_000, "got {internal_us}us");
        assert_eq!(read_us + wire_us + internal_us, duration_us);
    }
}
