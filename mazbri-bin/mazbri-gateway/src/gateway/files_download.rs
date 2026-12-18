//! Controlled PDF shortlink signing (HMAC-SHA256 + dual-secret rotation), outbound JSON
//! field rewriting, and redacted streaming download endpoint `GET /v1/files/{token_with_ext}`.

use super::access_log::GatewayAccessLogSnapshot;
use super::access_log::SnapshotStr;
use super::execution::{ProxyBody, ValidatedJsonStr};
use super::metrics::classify_error_class;
use super::rejection_log::AccessLogged;
use super::response::gateway_error_response_with_retry;
use crate::config::PayloadFilesConfig;
use crate::ratelimit::{LocalRateLimitDecision, LocalRateLimitInput, TransferRecord};
use crate::router::AppState;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use futures::Stream;
use hmac::{Hmac, KeyInit, Mac};
use mazbri_auth::TenantAccessError;
use mazbri_billing::ServedBy;
use mazbri_core::{
    AccessBillingFields, AccessPayloadFields, AccessTimingFields, OutcomeClass, TraceContext,
    classify_outcome,
};
use mazbri_payload_vault::{VaultAadContext, VaultError};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::borrow::Cow;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use subtle::ConstantTimeEq;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

pub const REDACTED_FILE_PATH: &str = "/v1/files/[REDACTED].pdf";
const MAX_TOKEN_WITH_EXT_LEN: usize = 2048;
const MAX_SEALED_PDF_OBJECT_BYTES: usize = 32 * 1024 * 1024 + 65_536;
const MAX_PDF_PLAINTEXT_BYTES: usize = 32 * 1024 * 1024;
const PDF_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const HMAC_TAG_LEN: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PdfFileTokenPayload {
    pub v: u8,
    pub tenant_id: String,
    pub scope_key: String,
    pub product_id: String,
    pub biz_fingerprint: String,
    pub pdf_object_key: String,
    pub exp: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenVerifyError {
    Forbidden(&'static str),
    Expired,
}

fn compute_hmac(secret: &[u8], data: &[u8]) -> [u8; HMAC_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Signs a [`PdfFileTokenPayload`] into an unpadded URL-safe Base64 token without `.` or `/`.
///
/// # Errors
///
/// Returns an error string if JSON serialization fails.
pub fn sign_pdf_file_token(
    cfg: &PayloadFilesConfig,
    payload: &PdfFileTokenPayload,
) -> Result<String, String> {
    let payload_bytes = serde_json::to_vec(payload)
        .map_err(|e| format!("failed to serialize pdf token payload: {e}"))?;
    let mac = compute_hmac(cfg.file_token_secret.as_bytes(), &payload_bytes);
    let mut combined = Vec::with_capacity(payload_bytes.len() + HMAC_TAG_LEN);
    combined.extend_from_slice(&payload_bytes);
    combined.extend_from_slice(&mac);
    Ok(URL_SAFE_NO_PAD.encode(combined))
}

/// Builds `{public_base_url}/v1/files/{token}.pdf`.
///
/// # Errors
///
/// Returns an error string if token signing fails.
pub fn build_pdf_download_url(
    cfg: &PayloadFilesConfig,
    payload: &PdfFileTokenPayload,
) -> Result<String, String> {
    let token = sign_pdf_file_token(cfg, payload)?;
    let base = cfg.public_base_url.trim().trim_end_matches('/');
    Ok(format!("{base}/v1/files/{token}.pdf"))
}

/// Verifies `token_with_ext` against current and previous HMAC secrets and checks `exp`.
///
/// # Errors
///
/// Returns [`TokenVerifyError::Forbidden`] on malformed/tampered tokens or [`TokenVerifyError::Expired`]
/// when `now_unix_secs > payload.exp`.
pub fn verify_pdf_file_token(
    cfg: &PayloadFilesConfig,
    token_with_ext: &str,
    now_unix_secs: i64,
) -> Result<PdfFileTokenPayload, TokenVerifyError> {
    if token_with_ext.len() > MAX_TOKEN_WITH_EXT_LEN {
        return Err(TokenVerifyError::Forbidden("token exceeds length limit"));
    }
    let Some(token) = token_with_ext.strip_suffix(".pdf") else {
        return Err(TokenVerifyError::Forbidden("missing .pdf suffix"));
    };
    if token.is_empty() || token.contains('.') || token.contains('/') {
        return Err(TokenVerifyError::Forbidden("invalid token characters"));
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| TokenVerifyError::Forbidden("invalid base64url token"))?;
    if decoded.len() <= HMAC_TAG_LEN {
        return Err(TokenVerifyError::Forbidden("truncated token"));
    }
    let (payload_bytes, sig_bytes) = decoded.split_at(decoded.len() - HMAC_TAG_LEN);

    let primary_mac = compute_hmac(cfg.file_token_secret.as_bytes(), payload_bytes);
    let mut valid_sig = bool::from(primary_mac.ct_eq(sig_bytes));
    if !valid_sig
        && let Some(ref prev_secret) = cfg.previous_file_token_secret
        && !prev_secret.is_empty()
    {
        let prev_mac = compute_hmac(prev_secret.as_bytes(), payload_bytes);
        valid_sig = bool::from(prev_mac.ct_eq(sig_bytes));
    }
    if !valid_sig {
        return Err(TokenVerifyError::Forbidden("invalid file token signature"));
    }

    let payload: PdfFileTokenPayload = serde_json::from_slice(payload_bytes)
        .map_err(|_| TokenVerifyError::Forbidden("malformed file token payload"))?;
    if payload.v != 1
        || Uuid::parse_str(&payload.tenant_id).is_err()
        || payload.scope_key.trim().is_empty()
        || payload.product_id.trim().is_empty()
        || payload.biz_fingerprint.trim().is_empty()
        || payload.pdf_object_key.trim().is_empty()
    {
        return Err(TokenVerifyError::Forbidden("invalid file token claims"));
    }
    if now_unix_secs > payload.exp {
        return Err(TokenVerifyError::Expired);
    }
    Ok(payload)
}

/// Rewrites `pdf_cache_url_jsonpath` in place on an outbound copy of `body`.
/// Returns `true` only if `body` is JSON and `mazbri_core::json_path::set_by_path` succeeded.
pub(crate) fn rewrite_outbound_pdf_url(
    body: &mut ProxyBody,
    json_path: &str,
    download_url: &str,
) -> bool {
    let mut json_value = match body {
        ProxyBody::JsonValue(val) => val.clone(),
        ProxyBody::ValidatedJsonRawStr(validated) => {
            let Ok(val) = serde_json::from_str::<serde_json::Value>(validated.as_str()) else {
                return false;
            };
            val
        }
        ProxyBody::JsonRawStr(raw) => {
            let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.as_ref()) else {
                return false;
            };
            val
        }
        ProxyBody::Empty | ProxyBody::Text(_) | ProxyBody::Binary(_) => return false,
    };

    if !mazbri_core::json_path::set_by_path(
        &mut json_value,
        json_path,
        serde_json::Value::String(download_url.to_string()),
    ) {
        return false;
    }

    match serde_json::to_string(&json_value) {
        Ok(encoded) => {
            if let Ok(validated) = ValidatedJsonStr::try_parse(encoded) {
                *body = ProxyBody::ValidatedJsonRawStr(validated);
            } else {
                *body = ProxyBody::JsonValue(json_value);
            }
            true
        }
        Err(_) => false,
    }
}

struct PdfAccessLogArgs<'a> {
    state: &'a AppState,
    trace_context: TraceContext,
    headers: &'a HeaderMap,
    client_ip: String,
    tenant_id: Option<Arc<str>>,
    tenant_code: Option<Arc<str>>,
    product_id: Option<Arc<str>>,
    status_code: u16,
    response_bytes: u64,
    duration_us: u64,
    error_code: String,
    error_stage: &'static str,
    payload: AccessPayloadFields,
}

fn emit_pdf_access_log(args: PdfAccessLogArgs<'_>) {
    let header_str = |name: &str| {
        args.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    };
    let is_success = (200..300).contains(&args.status_code);
    let outcome = if is_success {
        OutcomeClass::OK
    } else {
        classify_outcome(&args.error_code, args.error_stage, args.status_code)
    };
    let error_class = classify_error_class(args.status_code, is_success, &args.error_code);
    let service = if args.state.proxy_state.service_name.as_ref() == "mazbri-gateway" {
        Cow::Borrowed("mazbri-gateway")
    } else {
        Cow::Owned(args.state.proxy_state.service_name.as_ref().to_string())
    };
    args.state
        .proxy_state
        .enqueue_access_log(GatewayAccessLogSnapshot {
            message: if is_success {
                "request_completed"
            } else {
                "gateway_rejected"
            },
            service,
            trace_context: args.trace_context,
            tenant_id: args.tenant_id,
            tenant_code: args.tenant_code,
            product_id: args.product_id,
            supplier_id: None,
            supplier_code: None,
            channel_id: None,
            channel_code: None,
            attempt_order: None,
            api_key_id: None,
            method: "GET".to_string(),
            host_header: header_str("host"),
            path: REDACTED_FILE_PATH.to_string(),
            route_template: Some(Arc::from(REDACTED_FILE_PATH)),
            status_code: args.status_code,
            request_bytes: 0,
            response_bytes: args.response_bytes,
            user_agent: header_str("user-agent"),
            timing: AccessTimingFields {
                duration_us: args.duration_us,
                upstream_service_time_us: Some(0),
                dependency_wait_us: 0,
                internal_us: args.duration_us,
                post_response_us: 0,
            },
            billing: AccessBillingFields::default(),
            upstream_url: None,
            live_upstream: false,
            upstream_status_code: Some(0),
            client_ip: args.client_ip,
            xff: header_str("x-forwarded-for"),
            cache_hit: false,
            fallback_used: false,
            retry_reasons: Vec::new(),
            upstream_request_id: None,
            upstream_mode: SnapshotStr::Static("file_download"),
            contract_id: SnapshotStr::Static(""),
            error_code: args.error_code,
            error_stage: Cow::Borrowed(args.error_stage),
            outcome,
            error_class,
            payload: args.payload,
        });
}

struct PdfErrorContext<'a> {
    state: &'a AppState,
    trace_context: TraceContext,
    headers: &'a HeaderMap,
    client_ip: String,
    started_at: Instant,
    tenant_id: Option<Arc<str>>,
    tenant_code: Option<Arc<str>>,
    product_id: Option<Arc<str>>,
    payload: AccessPayloadFields,
}

#[derive(Clone, Copy)]
struct PdfErrorSpec<'a> {
    status: StatusCode,
    error_code: &'a str,
    message: &'a str,
    retry_after_secs: Option<u64>,
}

fn pdf_error_response(ctx: PdfErrorContext<'_>, spec: PdfErrorSpec<'_>) -> Response {
    let request_id = ctx.trace_context.request_id.to_string();
    let duration_us = mazbri_core::num::micros_u64(ctx.started_at.elapsed());
    let error_stage = match spec.status.as_u16() {
        429 => "ratelimit",
        400..=499 => "request",
        _ => "gateway",
    };
    emit_pdf_access_log(PdfAccessLogArgs {
        state: ctx.state,
        trace_context: ctx.trace_context,
        headers: ctx.headers,
        client_ip: ctx.client_ip,
        tenant_id: ctx.tenant_id,
        tenant_code: ctx.tenant_code,
        product_id: ctx.product_id,
        status_code: spec.status.as_u16(),
        response_bytes: 0,
        duration_us,
        error_code: spec.error_code.to_string(),
        error_stage,
        payload: ctx.payload,
    });
    let mut response = gateway_error_response_with_retry(
        spec.status,
        spec.error_code,
        spec.message,
        Some(request_id),
        spec.retry_after_secs,
    );
    response.extensions_mut().insert(AccessLogged);
    response
}

struct PdfChunkStream {
    data: Bytes,
    _permit: OwnedSemaphorePermit,
    local_ratelimiter: Arc<crate::ratelimit::LocalRateLimitEngine>,
    tenant_uuid: Uuid,
    bandwidth_enabled: bool,
    bytes_sent: u64,
    state: AppState,
    trace_context: TraceContext,
    headers: HeaderMap,
    client_ip: String,
    started_at: Instant,
    tenant_id_str: Arc<str>,
    tenant_code: Option<Arc<str>>,
    product_id: Arc<str>,
    payload_fields: AccessPayloadFields,
    emitted: bool,
}

impl Stream for PdfChunkStream {
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.data.is_empty() {
            return Poll::Ready(None);
        }
        let chunk_len = this.data.len().min(PDF_STREAM_CHUNK_BYTES);
        let chunk = this.data.split_to(chunk_len);
        let chunk_u64 = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        this.bytes_sent = this.bytes_sent.saturating_add(chunk_u64);
        this.local_ratelimiter.record_transfer(&TransferRecord {
            tenant_id: this.tenant_uuid,
            bytes_in: 0,
            bytes_out: chunk_u64,
            prepaid_request_bytes: 0,
            bandwidth_enabled: this.bandwidth_enabled,
        });
        Poll::Ready(Some(Ok(chunk)))
    }
}

impl Drop for PdfChunkStream {
    fn drop(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let duration_us = mazbri_core::num::micros_u64(self.started_at.elapsed());
        emit_pdf_access_log(PdfAccessLogArgs {
            state: &self.state,
            trace_context: self.trace_context.clone(),
            headers: &self.headers,
            client_ip: std::mem::take(&mut self.client_ip),
            tenant_id: Some(Arc::clone(&self.tenant_id_str)),
            tenant_code: self.tenant_code.take(),
            product_id: Some(Arc::clone(&self.product_id)),
            status_code: 200,
            response_bytes: self.bytes_sent,
            duration_us,
            error_code: String::new(),
            error_stage: "",
            payload: std::mem::take(&mut self.payload_fields),
        });
    }
}

struct VerifiedPdfDownload {
    token_payload: PdfFileTokenPayload,
    tenant_uuid: Uuid,
    tenant_id_arc: Arc<str>,
    tenant_code: Option<Arc<str>>,
    product_id_arc: Arc<str>,
    payload_fields: AccessPayloadFields,
    bandwidth_enabled: bool,
    permit: OwnedSemaphorePermit,
    vault_store: Arc<dyn mazbri_payload_vault::PayloadVaultStore>,
}

fn build_pdf_err_response(
    err_ctx_base: &PdfErrorContext<'_>,
    tenant_id: Option<Arc<str>>,
    tenant_code: Option<Arc<str>>,
    product_id: Option<Arc<str>>,
    payload: AccessPayloadFields,
    spec: PdfErrorSpec<'_>,
) -> Response {
    pdf_error_response(
        PdfErrorContext {
            state: err_ctx_base.state,
            trace_context: err_ctx_base.trace_context.clone(),
            headers: err_ctx_base.headers,
            client_ip: err_ctx_base.client_ip.clone(),
            started_at: err_ctx_base.started_at,
            tenant_id,
            tenant_code,
            product_id,
            payload,
        },
        spec,
    )
}

async fn check_pdf_tenant_security(
    state: &AppState,
    tenant_uuid: Uuid,
    client_ip_opt: Option<std::net::IpAddr>,
    err_ctx_base: &PdfErrorContext<'_>,
    ids: (&Arc<str>, &Arc<str>, &AccessPayloadFields),
) -> Result<Option<Arc<str>>, Box<Response>> {
    let (tenant_id_arc, product_id_arc, payload_fields) = ids;
    match state
        .tenant_security
        .verify_tenant_and_ip(tenant_uuid, client_ip_opt)
        .await
    {
        Ok(snap) => Ok(Some(Arc::from(snap.code.as_str()))),
        Err(TenantAccessError::Internal(_)) => Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            Some(Arc::clone(tenant_id_arc)),
            None,
            Some(Arc::clone(product_id_arc)),
            payload_fields.clone(),
            PdfErrorSpec {
                status: StatusCode::SERVICE_UNAVAILABLE,
                error_code: "E5030",
                message: "Tenant security verification temporarily unavailable",
                retry_after_secs: Some(1),
            },
        ))),
        Err(
            TenantAccessError::NotFound
            | TenantAccessError::Suspended
            | TenantAccessError::IpForbidden(_),
        ) => Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            Some(Arc::clone(tenant_id_arc)),
            None,
            Some(Arc::clone(product_id_arc)),
            payload_fields.clone(),
            PdfErrorSpec {
                status: StatusCode::FORBIDDEN,
                error_code: "E4030",
                message: "Tenant disabled or client IP not in whitelist",
                retry_after_secs: None,
            },
        ))),
    }
}

async fn verify_pdf_tenant_and_limits(
    state: &AppState,
    token_payload: PdfFileTokenPayload,
    client_ip_opt: Option<std::net::IpAddr>,
    err_ctx_base: &PdfErrorContext<'_>,
    vault_store: &Arc<dyn mazbri_payload_vault::PayloadVaultStore>,
) -> Result<VerifiedPdfDownload, Box<Response>> {
    let Ok(tenant_uuid) = Uuid::parse_str(&token_payload.tenant_id) else {
        return Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            None,
            None,
            None,
            AccessPayloadFields::default(),
            PdfErrorSpec {
                status: StatusCode::FORBIDDEN,
                error_code: "E4030",
                message: "invalid tenant identifier in file token",
                retry_after_secs: None,
            },
        )));
    };
    let tenant_id_arc: Arc<str> = Arc::from(token_payload.tenant_id.as_str());
    let product_id_arc: Arc<str> = Arc::from(token_payload.product_id.as_str());
    let payload_fields = AccessPayloadFields {
        payload_key: Cow::Owned(token_payload.pdf_object_key.clone()),
        biz_fingerprint: Cow::Owned(token_payload.biz_fingerprint.clone()),
        request_body_sha256: Cow::Borrowed(""),
        response_body_sha256: Cow::Borrowed(""),
        payload_stored: false,
        served_by: Cow::Borrowed(ServedBy::CbproVault.as_str()),
    };

    let tenant_code = check_pdf_tenant_security(
        state,
        tenant_uuid,
        client_ip_opt,
        err_ctx_base,
        (&tenant_id_arc, &product_id_arc, &payload_fields),
    )
    .await?;

    let bandwidth_enabled =
        match state
            .proxy_state
            .local_ratelimiter
            .check_outer_admission(&LocalRateLimitInput {
                tenant_id: tenant_uuid,
                product_id: Some(Arc::clone(&product_id_arc)),
                api_endpoint: REDACTED_FILE_PATH.to_string(),
                client_ip: err_ctx_base.client_ip.clone(),
                request_bytes: 1,
            }) {
            LocalRateLimitDecision::Allow {
                bandwidth_enabled, ..
            } => bandwidth_enabled,
            LocalRateLimitDecision::Deny {
                retry_after_ms,
                reason,
                ..
            } => {
                let retry_secs = retry_after_ms.div_ceil(1_000).max(1);
                return Err(Box::new(build_pdf_err_response(
                    err_ctx_base,
                    Some(tenant_id_arc),
                    tenant_code,
                    Some(product_id_arc),
                    payload_fields,
                    PdfErrorSpec {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        error_code: "E4290",
                        message: &reason,
                        retry_after_secs: Some(retry_secs),
                    },
                )));
            }
        };

    let Ok(permit) = Arc::clone(&state.proxy_state.pdf_download_semaphore).try_acquire_owned()
    else {
        return Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            Some(tenant_id_arc),
            tenant_code,
            Some(product_id_arc),
            payload_fields,
            PdfErrorSpec {
                status: StatusCode::TOO_MANY_REQUESTS,
                error_code: "E4290",
                message: "Too many concurrent PDF downloads",
                retry_after_secs: Some(1),
            },
        )));
    };

    Ok(VerifiedPdfDownload {
        token_payload,
        tenant_uuid,
        tenant_id_arc,
        tenant_code,
        product_id_arc,
        payload_fields,
        bandwidth_enabled,
        permit,
        vault_store: Arc::clone(vault_store),
    })
}

async fn authorize_pdf_download(
    state: &AppState,
    token_with_ext: &str,
    client_ip_opt: Option<std::net::IpAddr>,
    err_ctx_base: &PdfErrorContext<'_>,
) -> Result<VerifiedPdfDownload, Box<Response>> {
    let Some(files_cfg) = state.proxy_state.payload_files.as_ref() else {
        return Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            None,
            None,
            None,
            AccessPayloadFields::default(),
            PdfErrorSpec {
                status: StatusCode::NOT_FOUND,
                error_code: "E4040",
                message: "Controlled file download is not enabled",
                retry_after_secs: None,
            },
        )));
    };
    let Some(vault_store) = state.proxy_state.payload_vault.as_ref() else {
        return Err(Box::new(build_pdf_err_response(
            err_ctx_base,
            None,
            None,
            None,
            AccessPayloadFields::default(),
            PdfErrorSpec {
                status: StatusCode::SERVICE_UNAVAILABLE,
                error_code: "E5030",
                message: "Payload vault store is unavailable",
                retry_after_secs: Some(1),
            },
        )));
    };

    let token_payload =
        match verify_pdf_file_token(files_cfg, token_with_ext, chrono::Utc::now().timestamp()) {
            Ok(p) => p,
            Err(TokenVerifyError::Expired) => {
                return Err(Box::new(build_pdf_err_response(
                    err_ctx_base,
                    None,
                    None,
                    None,
                    AccessPayloadFields::default(),
                    PdfErrorSpec {
                        status: StatusCode::GONE,
                        error_code: "E4100",
                        message: "File download link has expired",
                        retry_after_secs: None,
                    },
                )));
            }
            Err(TokenVerifyError::Forbidden(reason)) => {
                return Err(Box::new(build_pdf_err_response(
                    err_ctx_base,
                    None,
                    None,
                    None,
                    AccessPayloadFields::default(),
                    PdfErrorSpec {
                        status: StatusCode::FORBIDDEN,
                        error_code: "E4030",
                        message: reason,
                        retry_after_secs: None,
                    },
                )));
            }
        };

    verify_pdf_tenant_and_limits(
        state,
        token_payload,
        client_ip_opt,
        err_ctx_base,
        vault_store,
    )
    .await
}

async fn fetch_and_unseal_pdf(
    state: &AppState,
    verified: &VerifiedPdfDownload,
    err_ctx_base: &PdfErrorContext<'_>,
) -> Result<Vec<u8>, Box<Response>> {
    let mk_err = |spec| {
        Box::new(pdf_error_response(
            PdfErrorContext {
                state: err_ctx_base.state,
                trace_context: err_ctx_base.trace_context.clone(),
                headers: err_ctx_base.headers,
                client_ip: err_ctx_base.client_ip.clone(),
                started_at: err_ctx_base.started_at,
                tenant_id: Some(Arc::clone(&verified.tenant_id_arc)),
                tenant_code: verified.tenant_code.clone(),
                product_id: Some(Arc::clone(&verified.product_id_arc)),
                payload: verified.payload_fields.clone(),
            },
            spec,
        ))
    };

    let sealed_bytes = match verified
        .vault_store
        .get_object(
            &verified.token_payload.pdf_object_key,
            MAX_SEALED_PDF_OBJECT_BYTES,
        )
        .await
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(mk_err(PdfErrorSpec {
                status: StatusCode::NOT_FOUND,
                error_code: "E4040",
                message: "PDF object not found",
                retry_after_secs: None,
            }));
        }
        Err(err) => {
            let (status, code) = if err.is_transient() {
                (StatusCode::SERVICE_UNAVAILABLE, "E5030")
            } else {
                (StatusCode::BAD_GATEWAY, "E5020")
            };
            return Err(mk_err(PdfErrorSpec {
                status,
                error_code: code,
                message: "Failed to fetch PDF object from vault",
                retry_after_secs: err.is_transient().then_some(1),
            }));
        }
    };

    let pdf_bytes = match state
        .proxy_state
        .keyring_provider
        .open_envelope(
            VaultAadContext::ReportPdf {
                scope_key: &verified.token_payload.scope_key,
                object_key: &verified.token_payload.pdf_object_key,
            },
            &sealed_bytes,
            MAX_PDF_PLAINTEXT_BYTES,
        )
        .await
    {
        Ok(plain) => plain,
        Err(VaultError::UnknownKeyVersion(_) | VaultError::KeyringRefresh(_)) => {
            drop(sealed_bytes);
            return Err(mk_err(PdfErrorSpec {
                status: StatusCode::SERVICE_UNAVAILABLE,
                error_code: "E5030",
                message: "Vault decryption keyring unavailable",
                retry_after_secs: Some(1),
            }));
        }
        Err(_) => {
            drop(sealed_bytes);
            return Err(mk_err(PdfErrorSpec {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                error_code: "E5000",
                message: "Failed to unseal PDF report",
                retry_after_secs: None,
            }));
        }
    };
    drop(sealed_bytes);

    if !pdf_bytes.starts_with(b"%PDF-") {
        return Err(mk_err(PdfErrorSpec {
            status: StatusCode::BAD_GATEWAY,
            error_code: "E5020",
            message: "Stored object is not a valid PDF document",
            retry_after_secs: None,
        }));
    }
    Ok(pdf_bytes)
}

/// Public controlled PDF streaming download endpoint `GET /v1/files/{token_with_ext}`.
pub async fn download_pdf_handler(
    State(state): State<AppState>,
    Path(token_with_ext): Path<String>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    trace_ext: Option<Extension<TraceContext>>,
) -> Response {
    let started_at = Instant::now();
    let trace_context = trace_ext.map_or_else(TraceContext::current, |Extension(t)| t);
    let client_ip_opt = state.ip_extractor.extract(&headers, Some(peer_addr));
    let client_ip_str = client_ip_opt.map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
    let err_ctx_base = PdfErrorContext {
        state: &state,
        trace_context: trace_context.clone(),
        headers: &headers,
        client_ip: client_ip_str.clone(),
        started_at,
        tenant_id: None,
        tenant_code: None,
        product_id: None,
        payload: AccessPayloadFields::default(),
    };

    let verified =
        match authorize_pdf_download(&state, &token_with_ext, client_ip_opt, &err_ctx_base).await {
            Ok(v) => v,
            Err(resp) => return *resp,
        };
    let pdf_bytes = match fetch_and_unseal_pdf(&state, &verified, &err_ctx_base).await {
        Ok(bytes) => bytes,
        Err(resp) => return *resp,
    };

    let total_len = pdf_bytes.len();
    let stream = PdfChunkStream {
        data: Bytes::from(pdf_bytes),
        _permit: verified.permit,
        local_ratelimiter: Arc::clone(&state.proxy_state.local_ratelimiter),
        tenant_uuid: verified.tenant_uuid,
        bandwidth_enabled: verified.bandwidth_enabled,
        bytes_sent: 0,
        state,
        trace_context,
        headers,
        client_ip: client_ip_str,
        started_at,
        tenant_id_str: verified.tenant_id_arc,
        tenant_code: verified.tenant_code,
        product_id: verified.product_id_arc,
        payload_fields: verified.payload_fields,
        emitted: false,
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(header::CACHE_CONTROL, "private, no-store");
    if let Ok(len_hdr) = HeaderValue::from_str(&total_len.to_string()) {
        builder = builder.header(header::CONTENT_LENGTH, len_hdr);
    }
    let mut response = builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    response.extensions_mut().insert(AccessLogged);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_files_cfg(prev: Option<&str>) -> PayloadFilesConfig {
        PayloadFilesConfig {
            public_base_url: "https://gw.example.com/".to_string(),
            file_token_secret: "0123456789abcdef0123456789abcdef".to_string(),
            previous_file_token_secret: prev.map(str::to_string),
            max_concurrent_pdf_downloads: 8,
            token_ttl_secs: 1_800,
        }
    }

    fn sample_payload(exp: i64) -> PdfFileTokenPayload {
        PdfFileTokenPayload {
            v: 1,
            tenant_id: Uuid::now_v7().to_string(),
            scope_key: "__shared__".to_string(),
            product_id: "8000000001".to_string(),
            biz_fingerprint: "a".repeat(64),
            pdf_object_key: "v1/reports/__shared__/8000000001/fp/pdf.mzpv".to_string(),
            exp,
        }
    }

    #[test]
    fn token_sign_verify_dual_secret_rotation_and_expiration() {
        let old_cfg = test_files_cfg(None);
        let payload = sample_payload(2_000_000_000);
        let url = build_pdf_download_url(&old_cfg, &payload).expect("build url");
        let suffix = url
            .strip_prefix("https://gw.example.com/v1/files/")
            .expect("prefix");
        let token_only = suffix.strip_suffix(".pdf").expect(".pdf suffix");
        assert!(!token_only.contains('.'));
        assert!(!token_only.contains('/'));

        // Rotate secret: old secret moves to previous_file_token_secret.
        let rotated_cfg = PayloadFilesConfig {
            public_base_url: "https://gw.example.com".to_string(),
            file_token_secret: "fedcba9876543210fedcba9876543210".to_string(),
            previous_file_token_secret: Some(old_cfg.file_token_secret.clone()),
            max_concurrent_pdf_downloads: 8,
            token_ttl_secs: 1_800,
        };
        let verified =
            verify_pdf_file_token(&rotated_cfg, suffix, 1_999_999_999).expect("previous secret");
        assert_eq!(verified, payload);

        // Expired token returns TokenVerifyError::Expired -> HTTP 410.
        assert_eq!(
            verify_pdf_file_token(&rotated_cfg, suffix, 2_000_000_001),
            Err(TokenVerifyError::Expired)
        );

        // Tampered or dot-containing token returns Forbidden.
        assert!(matches!(
            verify_pdf_file_token(&rotated_cfg, "a.b.pdf", 1_999_999_999),
            Err(TokenVerifyError::Forbidden(_))
        ));
        assert!(matches!(
            verify_pdf_file_token(&rotated_cfg, "missing_ext", 1_999_999_999),
            Err(TokenVerifyError::Forbidden(_))
        ));
    }

    #[test]
    fn outbound_pdf_url_rewrite_does_not_mutate_missing_path() {
        let mut body = ProxyBody::ValidatedJsonRawStr(
            ValidatedJsonStr::try_parse(
                r#"{"code":0,"data":{"report_url":"https://up/a.pdf"}}"#.into(),
            )
            .unwrap(),
        );
        assert!(rewrite_outbound_pdf_url(
            &mut body,
            "$.data.report_url",
            "https://gw.example.com/v1/files/tok.pdf"
        ));
        let ProxyBody::ValidatedJsonRawStr(ref v) = body else {
            panic!("expected ValidatedJsonRawStr");
        };
        let parsed: serde_json::Value = serde_json::from_str(v.as_str()).unwrap();
        assert_eq!(
            parsed["data"]["report_url"],
            "https://gw.example.com/v1/files/tok.pdf"
        );

        assert!(!rewrite_outbound_pdf_url(
            &mut body,
            "$.data.missing_field",
            "https://gw.example.com/v1/files/tok2.pdf"
        ));
    }

    fn test_cert_for_files() -> mazbri_tls::ManagedCertificate {
        static CERT: std::sync::OnceLock<mazbri_tls::ManagedCertificate> =
            std::sync::OnceLock::new();
        CERT.get_or_init(|| {
            let dir =
                std::env::temp_dir().join(format!("mazbri-files-test-cert-{}", Uuid::now_v7()));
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
        let cert = test_cert_for_files();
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

    fn test_app_state_with_log_rx(
        files_cfg: Option<PayloadFilesConfig>,
        vault_store: Option<Arc<dyn mazbri_payload_vault::PayloadVaultStore>>,
    ) -> (
        AppState,
        tokio::sync::mpsc::Receiver<GatewayAccessLogSnapshot>,
    ) {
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
        let (log_tx, log_rx) = crate::gateway::access_log::test_capture_channel(16);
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
            payload_vault: vault_store,
            payload_archive: None,
            singleflight: crate::gateway::singleflight::SingleflightCoordinator::new(deps.redis),
            pdf_download_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            payload_files: files_cfg,
            services_config: deps.services_config,
            fallback_store_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            cache_populate_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            access_log_tx: Some(log_tx),
        };
        let state = AppState {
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
        };
        (state, log_rx)
    }

    #[tokio::test]
    async fn download_pdf_handler_expired_token_returns_410_json_and_redacted_access_log() {
        let cfg = test_files_cfg(None);
        let expired_payload = sample_payload(1_000_000);
        let token = sign_pdf_file_token(&cfg, &expired_payload).expect("sign");
        let token_with_ext = format!("{token}.pdf");

        let store = Arc::new(mazbri_payload_vault::InMemoryVaultStore::new());
        let (state, mut log_rx) = test_app_state_with_log_rx(Some(cfg), Some(store));
        let peer: SocketAddr = "127.0.0.1:40000".parse().expect("addr");
        let resp = download_pdf_handler(
            State(state),
            Path(token_with_ext),
            ConnectInfo(peer),
            HeaderMap::new(),
            None,
        )
        .await;

        assert_eq!(resp.status(), StatusCode::GONE);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("body bytes");
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).expect("json 410");
        assert_eq!(json["success"], false);
        assert_eq!(json["status"], 410);
        assert!(
            json["error"]
                .as_str()
                .is_some_and(|e| e.contains("[E4100]")),
            "expected [E4100] error JSON, got {json}"
        );

        let log = log_rx.try_recv().expect("410 access log snapshot");
        assert_eq!(log.path, REDACTED_FILE_PATH);
        assert_eq!(log.route_template.as_deref(), Some(REDACTED_FILE_PATH));
        assert_eq!(log.status_code, 410);
        assert_eq!(log.error_code, "E4100");
        assert_eq!(log.request_bytes, 0);
        assert_eq!(log.response_bytes, 0);
    }

    #[tokio::test]
    async fn pdf_chunk_stream_drop_emits_redacted_path_and_records_bytes_in_zero() {
        use futures::StreamExt;

        let (state, mut log_rx) = test_app_state_with_log_rx(None, None);
        let tenant_uuid = Uuid::now_v7();

        let permit = Arc::clone(&state.proxy_state.pdf_download_semaphore)
            .try_acquire_owned()
            .expect("permit");
        let mut stream = PdfChunkStream {
            data: Bytes::from(vec![b'P'; 80_000]),
            _permit: permit,
            local_ratelimiter: Arc::clone(&state.proxy_state.local_ratelimiter),
            tenant_uuid,
            bandwidth_enabled: true,
            bytes_sent: 0,
            state: state.clone(),
            trace_context: TraceContext::current(),
            headers: HeaderMap::new(),
            client_ip: "127.0.0.1".to_string(),
            started_at: Instant::now(),
            tenant_id_str: Arc::from(tenant_uuid.to_string()),
            tenant_code: Some(Arc::from("T1")),
            product_id: Arc::from("8000000001"),
            payload_fields: AccessPayloadFields {
                payload_key: Cow::Borrowed("v1/reports/__shared__/8000000001/fp/pdf.mzpv"),
                biz_fingerprint: Cow::Borrowed("fp"),
                request_body_sha256: Cow::Borrowed(""),
                response_body_sha256: Cow::Borrowed(""),
                payload_stored: false,
                served_by: Cow::Borrowed(ServedBy::CbproVault.as_str()),
            },
            emitted: false,
        };

        // Poll exactly one 64 KiB chunk (65_536 bytes), then drop early.
        let first_chunk = stream.next().await.expect("chunk").expect("infallible ok");
        assert_eq!(first_chunk.len(), PDF_STREAM_CHUNK_BYTES);
        drop(stream);

        let log = log_rx
            .try_recv()
            .expect("drop must emit redacted access log");
        assert_eq!(log.path, REDACTED_FILE_PATH);
        assert_eq!(log.route_template.as_deref(), Some(REDACTED_FILE_PATH));
        assert_eq!(log.status_code, 200);
        assert_eq!(log.request_bytes, 0);
        assert_eq!(
            log.response_bytes,
            u64::try_from(PDF_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX)
        );

        // Verify PdfChunkStream::poll_next records bytes_in: 0 (no double-debit of ingress).
        let prod_src = include_str!("files_download.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("prod source");
        let poll_fn = prod_src
            .split("impl Stream for PdfChunkStream")
            .nth(1)
            .and_then(|s| s.split("impl Drop for PdfChunkStream").next())
            .expect("PdfChunkStream Stream impl");
        assert!(poll_fn.contains("bytes_in: 0"));
        assert!(poll_fn.contains("prepaid_request_bytes: 0"));
        assert!(poll_fn.contains("bytes_out: chunk_u64"));
        assert!(
            state
                .proxy_state
                .local_ratelimiter
                .flush_usage_buffer()
                .is_empty()
        );
    }
}
