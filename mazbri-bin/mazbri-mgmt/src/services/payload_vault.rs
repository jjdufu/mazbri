use crate::analytics_client::{AnalyticsError, AnalyticsHttpClient, PayloadIndexLookupRequest};
use crate::handlers::state::AppState;
use crate::middleware::auth::{AdminClaims, ROLE_SUPER_ADMIN};
use crate::repositories::admin as admin_repo;
use crate::services::mfa::second_factor::{self, FactorError, FactorInput, FactorMethod};
use crate::services::mfa::step_up::{self, StepUpMethod};
use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use chrono::Utc;
use mazbri_core::metrics::{MetricsBuilder, REGISTRY, register_collector_once};
use mazbri_core::redis::RedisClient;
use mazbri_payload_vault::{
    AuditArchiveBundle, SHARED_SCOPE_KEY, VaultAadContext, VaultError,
    extract_data_uri_attachments, sha256_hex,
};
use prometheus::CounterVec;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{Cursor, Write};
use std::sync::{Arc, LazyLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;
use zip::write::SimpleFileOptions;
use zip::{AesMode, CompressionMethod, ZipWriter};

const MAX_PREVIEW_BASE64_BYTES: usize = 4096;
const MAX_PREVIEW_TOTAL_BYTES: usize = 64 * 1024;
const MAX_BUNDLE_OBJECT_BYTES: usize = 64 * 1024 * 1024;
const MAX_BUNDLE_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_EXPORT_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const EXPORT_TICKET_TTL_SECS: usize = 90;

pub static PAYLOAD_VAULT_ERRORS_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "mazbri_mgmt_payload_vault_errors_total",
        "Silent payload vault errors by reason",
        &["reason"],
    )
});

/// 注册静默报文库指标（仅含无敏感信息标签 `reason`）。
///
/// # Errors
///
/// Prometheus 注册失败时返回错误。
pub fn register_payload_vault_metrics() -> Result<(), prometheus::Error> {
    register_collector_once(&REGISTRY, Box::new(PAYLOAD_VAULT_ERRORS_TOTAL.clone()))
}

fn record_vault_error(reason: &'static str) {
    PAYLOAD_VAULT_ERRORS_TOTAL
        .with_label_values(&[reason])
        .inc();
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadStepUpRequest {
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadStepUpResponse {
    pub active: bool,
    pub expires_at: i64,
    pub remaining_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadVaultLookupRequest {
    pub tenant_id: String,
    pub product_id: String,
    pub timestamp_ns: String,
    pub request_id: String,
    pub event_id: String,
    pub attempt_order: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadVaultPreviewResponse {
    pub request_body: String,
    pub response_body: String,
    pub request_body_sha256: String,
    pub response_body_sha256: String,
    pub biz_fingerprint: String,
    pub served_by: String,
    pub truncated: bool,
    pub original_bytes: usize,
    pub omitted_base64_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadExportTicketResponse {
    pub export_ticket: String,
    pub expires_in_secs: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadExportRequest {
    pub export_ticket: String,
    #[serde(deserialize_with = "deserialize_zeroizing_string")]
    pub password: Zeroizing<String>,
}

fn deserialize_zeroizing_string<'de, D>(deserializer: D) -> Result<Zeroizing<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Zeroizing::new)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ExportTicketRecord {
    sid: String,
    uid: String,
    auth_epoch: i64,
    tenant_id: String,
    product_id: String,
    request_id: String,
    attempt_order: u32,
    payload_key: String,
    biz_fingerprint: String,
}

type SilentResult<T> = Result<T, Box<Response>>;

struct ExportEntries {
    dir_name: String,
    files: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedVaultActor {
    pub user_id: uuid::Uuid,
    pub auth_epoch: i64,
}

fn export_ticket_key(ticket: &str) -> String {
    format!("admin:payload_export_ticket:{ticket}")
}

fn silent_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "success": false,
            "code": code,
            "error": message,
        })),
    )
        .into_response()
}

fn silent_forbidden() -> Response {
    silent_error(StatusCode::FORBIDDEN, "FORBIDDEN", "无权访问")
}

fn silent_unavailable(reason: &'static str, status: StatusCode, code: &str, msg: &str) -> Response {
    record_vault_error(reason);
    silent_error(status, code, msg)
}

fn fail_silent<T>(resp: Response) -> SilentResult<T> {
    Err(Box::new(resp))
}

fn map_analytics_error_silently(err: &AnalyticsError) -> Response {
    match err {
        AnalyticsError::Timeout { .. } => silent_unavailable(
            "analytics_timeout",
            StatusCode::GATEWAY_TIMEOUT,
            "ANALYTICS_TIMEOUT",
            "查询超时，请稍后重试",
        ),
        AnalyticsError::Unavailable {
            retry_after_secs, ..
        } => {
            record_vault_error("analytics_unavailable");
            let mut resp = (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "success": false,
                    "code": "ANALYTICS_UNAVAILABLE",
                    "error": "分析服务暂不可用",
                    "retry_after_secs": retry_after_secs,
                })),
            )
                .into_response();
            if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            resp
        }
        AnalyticsError::Upstream { status, .. } if status.is_client_error() => {
            silent_error(*status, "INVALID_REQUEST", "查询参数无效")
        }
        AnalyticsError::BadResponse { .. } | AnalyticsError::Upstream { .. } => silent_unavailable(
            "analytics_bad_gateway",
            StatusCode::BAD_GATEWAY,
            "ANALYTICS_BAD_GATEWAY",
            "分析服务响应异常",
        ),
    }
}

fn map_vault_error_silently(err: &VaultError) -> Response {
    match err {
        VaultError::ObjectTooLarge { .. } | VaultError::DecompressLimitExceeded { .. } => {
            silent_unavailable(
                "payload_too_large",
                StatusCode::BAD_GATEWAY,
                "PAYLOAD_TOO_LARGE",
                "报文体积超出限制",
            )
        }
        VaultError::KeyringNotInitialized
        | VaultError::UnknownKeyVersion(_)
        | VaultError::KeyringRefresh(_) => silent_unavailable(
            "keyring_error",
            StatusCode::SERVICE_UNAVAILABLE,
            "KEYRING_UNAVAILABLE",
            "密钥环暂不可用",
        ),
        VaultError::TransientStorage(_) | VaultError::Storage(_) => silent_unavailable(
            "vault_storage_error",
            StatusCode::SERVICE_UNAVAILABLE,
            "VAULT_UNAVAILABLE",
            "归档存储暂不可用",
        ),
        VaultError::InvalidEnvelope(_)
        | VaultError::ForbiddenSharedAudit(_)
        | VaultError::InvalidAadBinding(_)
        | VaultError::Compression(_)
        | VaultError::Crypto(_)
        | VaultError::InvalidPayload(_)
        | VaultError::InvalidConfig(_) => silent_unavailable(
            "envelope_error",
            StatusCode::BAD_GATEWAY,
            "ENVELOPE_ERROR",
            "归档解封失败",
        ),
    }
}

/// 实时核验静默报文库操作者资格；任何不满足均静默返回普通 `403 FORBIDDEN`。
///
/// # Errors
///
/// 不满足权限返回 `403 FORBIDDEN`；数据库故障返回静默 `503`。
pub async fn verify_payload_vault_actor(
    admin_db: &PgPool,
    claims: &AdminClaims,
) -> SilentResult<VerifiedVaultActor> {
    if uuid::Uuid::parse_str(&claims.sid).is_err() {
        return fail_silent(silent_forbidden());
    }
    let Ok(user_id) = uuid::Uuid::parse_str(&claims.user_id) else {
        return fail_silent(silent_forbidden());
    };
    let row = admin_repo::get_payload_vault_actor(admin_db, user_id)
        .await
        .map_err(|_| {
            Box::new(silent_unavailable(
                "admin_db_error",
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "服务暂不可用",
            ))
        })?;
    let Some(row) = row else {
        return fail_silent(silent_forbidden());
    };
    if !is_payload_vault_actor_allowed(&row, claims) {
        return fail_silent(silent_forbidden());
    }
    Ok(VerifiedVaultActor {
        user_id,
        auth_epoch: row.auth_epoch,
    })
}

#[must_use]
fn is_payload_vault_actor_allowed(
    row: &admin_repo::PayloadVaultActorRow,
    claims: &AdminClaims,
) -> bool {
    row.is_active
        && row.mfa.mfa_enabled
        && row.auth_epoch == claims.auth_epoch
        && row.role == claims.role
        && (row.role == ROLE_SUPER_ADMIN || (row.mfa.mfa_required && row.payload_access_enabled))
}

fn validate_lookup_request(
    req: &PayloadVaultLookupRequest,
) -> SilentResult<PayloadIndexLookupRequest> {
    let tenant_id = req.tenant_id.trim();
    let product_id = req.product_id.trim();
    let timestamp_ns = req.timestamp_ns.trim();
    let request_id = req.request_id.trim();
    let event_id = req.event_id.trim();
    if tenant_id.is_empty()
        || tenant_id == SHARED_SCOPE_KEY
        || product_id.is_empty()
        || timestamp_ns.is_empty()
        || request_id.is_empty()
        || event_id.is_empty()
    {
        return Err(Box::new(silent_error(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "查询参数不完整或非法",
        )));
    }
    if !matches!(timestamp_ns.parse::<i64>(), Ok(ts) if ts > 0) {
        return Err(Box::new(silent_error(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "timestamp_ns 非法",
        )));
    }
    Ok(PayloadIndexLookupRequest {
        tenant_id: tenant_id.to_string(),
        product_id: product_id.to_string(),
        timestamp_ns: timestamp_ns.to_string(),
        request_id: request_id.to_string(),
        event_id: event_id.to_string(),
        attempt_order: req.attempt_order,
    })
}

fn classify_step_up_factor(
    raw_code: &str,
    expected_digits: u32,
) -> Result<(Option<&str>, Option<String>), &'static str> {
    const BACKUP_CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let trimmed = raw_code.trim();
    let expected_len = if expected_digits == 8 { 8 } else { 6 };
    if trimmed.len() == expected_len && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((Some(trimmed), None));
    }
    let normalized = trimmed.to_ascii_uppercase();
    if normalized.len() == 8
        && normalized
            .bytes()
            .all(|byte| BACKUP_CHARSET.contains(&byte))
    {
        return Ok((None, Some(normalized)));
    }
    Err("INVALID_CODE")
}

async fn verify_step_up_factor(
    state: &AppState,
    user_id: uuid::Uuid,
    code: &str,
) -> SilentResult<second_factor::FactorSuccess> {
    let Ok(mfa_service) = state.mfa_cache.get().await else {
        return fail_silent(silent_unavailable(
            "mfa_cache_error",
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "服务暂不可用",
        ));
    };
    let Ok((totp_code, backup_code)) =
        classify_step_up_factor(code, mfa_service.config().digits)
    else {
        return Err(Box::new(silent_error(
            StatusCode::BAD_REQUEST,
            "INVALID_CODE",
            "验证码无效",
        )));
    };
    second_factor::verify_second_factor(FactorInput {
        pool: &state.admin_db,
        redis: &state.redis,
        service: &mfa_service,
        user_id,
        totp_code,
        backup_code: backup_code.as_deref(),
    })
    .await
    .map_err(|err| {
        Box::new(match err {
            FactorError::Reused => silent_error(
                StatusCode::CONFLICT,
                "CODE_REUSED",
                "验证码已使用，请等待下一周期",
            ),
            FactorError::NotEnabled | FactorError::Locked { .. } => silent_forbidden(),
            FactorError::Invalid { .. } | FactorError::InvalidRequest => {
                silent_error(StatusCode::BAD_REQUEST, "INVALID_CODE", "验证码无效")
            }
            FactorError::Unavailable => silent_unavailable(
                "mfa_verify_unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "服务暂不可用",
            ),
        })
    })
}

async fn rollback_backup_if_needed(
    pool: &PgPool,
    user_id: uuid::Uuid,
    restore: Option<&second_factor::BackupRestore>,
) {
    if let Some(restore) = restore {
        let _ = second_factor::restore_backup_code(pool, user_id, restore).await;
    }
}

/// 静默 30 秒二次提权（先校验隐式资格，再验证 TOTP / 恢复码，严禁触发 `MFA_NOT_ENABLED`）。
pub async fn step_up(
    state: &AppState,
    claims: &AdminClaims,
    req: &PayloadStepUpRequest,
) -> Response {
    let actor = match verify_payload_vault_actor(&state.admin_db, claims).await {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let trimmed = req.code.trim();
    if trimmed.is_empty() {
        return silent_error(StatusCode::BAD_REQUEST, "INVALID_CODE", "验证码不能为空");
    }
    let now = Utc::now().timestamp();
    let Some(sxp) = claims.sxp else {
        return silent_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "会话无效");
    };
    if step_up::effective_ttl(step_up::PAYLOAD_READ_TTL_SECS, sxp, now).is_none() {
        return silent_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "会话已过期");
    }
    let verified = match verify_step_up_factor(state, actor.user_id, trimmed).await {
        Ok(ok) => ok,
        Err(resp) => return *resp,
    };

    if verified.auth_epoch != actor.auth_epoch {
        rollback_backup_if_needed(
            &state.admin_db,
            actor.user_id,
            verified.backup_restore.as_ref(),
        )
        .await;
        return silent_forbidden();
    }

    let method = match verified.method {
        FactorMethod::Totp => StepUpMethod::Totp,
        FactorMethod::BackupCode => StepUpMethod::BackupCode,
    };
    match step_up::grant_payload_read_window(
        &state.redis,
        &claims.sid,
        &claims.user_id,
        actor.auth_epoch,
        sxp,
        method,
    )
    .await
    {
        Ok(Some(grant)) => crate::response::ApiResponse::ok(PayloadStepUpResponse {
            active: true,
            expires_at: grant.expires_at,
            remaining_secs: grant.remaining_secs,
        })
        .into_response(),
        Ok(None) => {
            rollback_backup_if_needed(
                &state.admin_db,
                actor.user_id,
                verified.backup_restore.as_ref(),
            )
            .await;
            silent_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "会话已过期")
        }
        Err(_) => {
            rollback_backup_if_needed(
                &state.admin_db,
                actor.user_id,
                verified.backup_restore.as_ref(),
            )
            .await;
            silent_unavailable(
                "redis_error",
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "服务暂不可用",
            )
        }
    }
}

async fn load_and_verify_audit_bundle(
    state: &AppState,
    tenant_id: &str,
    payload_key: &str,
    expected_req_sha: Option<&str>,
    expected_resp_sha: Option<&str>,
) -> SilentResult<AuditArchiveBundle> {
    let store = state.payload_vault_store.as_ref().ok_or_else(|| {
        Box::new(silent_unavailable(
            "vault_not_configured",
            StatusCode::SERVICE_UNAVAILABLE,
            "VAULT_UNAVAILABLE",
            "归档存储未配置",
        ))
    })?;
    let frame = store
        .get_object(payload_key, MAX_BUNDLE_OBJECT_BYTES)
        .await
        .map_err(|e| Box::new(map_vault_error_silently(&e)))?
        .ok_or_else(|| {
            Box::new(silent_error(
                StatusCode::NOT_FOUND,
                "PAYLOAD_NOT_FOUND",
                "报文归档不存在",
            ))
        })?;

    let plaintext = state
        .payload_vault_keyring
        .open_envelope(
            VaultAadContext::Audit {
                tenant_id,
                object_key: payload_key,
            },
            &frame,
            MAX_BUNDLE_DECOMPRESSED_BYTES,
        )
        .await
        .map_err(|e| Box::new(map_vault_error_silently(&e)))?;

    let bundle: AuditArchiveBundle = serde_json::from_slice(&plaintext).map_err(|_| {
        Box::new(silent_unavailable(
            "envelope_error",
            StatusCode::BAD_GATEWAY,
            "ENVELOPE_ERROR",
            "归档格式非法",
        ))
    })?;
    if !bundle.verify_hashes() {
        return fail_silent(silent_unavailable(
            "hash_mismatch",
            StatusCode::BAD_GATEWAY,
            "HASH_MISMATCH",
            "归档完整性校验失败",
        ));
    }
    if let Some(expected) = expected_req_sha.filter(|s| !s.is_empty())
        && expected != bundle.request_body_sha256
    {
        return fail_silent(silent_unavailable(
            "hash_mismatch",
            StatusCode::BAD_GATEWAY,
            "HASH_MISMATCH",
            "请求体摘要校验失败",
        ));
    }
    if let Some(expected) = expected_resp_sha.filter(|s| !s.is_empty())
        && expected != bundle.response_body_sha256
    {
        return fail_silent(silent_unavailable(
            "hash_mismatch",
            StatusCode::BAD_GATEWAY,
            "HASH_MISMATCH",
            "响应体摘要校验失败",
        ));
    }
    Ok(bundle)
}

fn looks_like_base64_payload(raw: &str) -> bool {
    if raw.len() <= MAX_PREVIEW_BASE64_BYTES {
        return false;
    }
    if raw.starts_with("data:") && raw.contains(";base64,") {
        return true;
    }
    if !raw.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_' | b'\r' | b'\n')
    }) {
        return false;
    }
    let compact: String = raw.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    compact.len() > MAX_PREVIEW_BASE64_BYTES
        && (base64::engine::general_purpose::STANDARD
            .decode(&compact)
            .is_ok()
            || base64::engine::general_purpose::URL_SAFE
                .decode(&compact)
                .is_ok())
}

fn redact_large_base64_in_json(
    value: &mut serde_json::Value,
    path: &str,
    omitted_paths: &mut Vec<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                let child_path = format!("{path}.{k}");
                redact_large_base64_in_json(child, &child_path, omitted_paths);
            }
        }
        serde_json::Value::Array(items) => {
            for (idx, child) in items.iter_mut().enumerate() {
                let child_path = format!("{path}[{idx}]");
                redact_large_base64_in_json(child, &child_path, omitted_paths);
            }
        }
        serde_json::Value::String(text) if looks_like_base64_payload(text) => {
            let byte_len = text.len();
            *text = format!("[OMITTED_BASE64: {byte_len} bytes]");
            omitted_paths.push(path.to_string());
        }
        _ => {}
    }
}

fn format_body_for_preview(raw: &[u8], prefix: &str, omitted_paths: &mut Vec<String>) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = serde_json::from_slice::<serde_json::Value>(raw) {
        redact_large_base64_in_json(&mut parsed, prefix, omitted_paths);
        return serde_json::to_string_pretty(&parsed).unwrap_or_default();
    }
    let text = String::from_utf8_lossy(raw);
    if looks_like_base64_payload(&text) {
        omitted_paths.push(prefix.to_string());
        return format!("[OMITTED_BASE64: {} bytes]", text.len());
    }
    text.into_owned()
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = 0usize;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    input[..end].to_string()
}

fn build_preview_response(
    bundle: &AuditArchiveBundle,
    biz_fingerprint: String,
    served_by: String,
) -> PayloadVaultPreviewResponse {
    let original_bytes = bundle
        .request_body
        .len()
        .saturating_add(bundle.response_body.len());
    let mut omitted_base64_paths = Vec::new();
    let mut request_body =
        format_body_for_preview(&bundle.request_body, "request", &mut omitted_base64_paths);
    let mut response_body =
        format_body_for_preview(&bundle.response_body, "response", &mut omitted_base64_paths);

    let total_len = request_body.len().saturating_add(response_body.len());
    let truncated = if total_len > MAX_PREVIEW_TOTAL_BYTES {
        let half = MAX_PREVIEW_TOTAL_BYTES / 2;
        if request_body.len() <= half {
            let rem = MAX_PREVIEW_TOTAL_BYTES.saturating_sub(request_body.len());
            response_body = truncate_utf8(&response_body, rem);
        } else if response_body.len() <= half {
            let rem = MAX_PREVIEW_TOTAL_BYTES.saturating_sub(response_body.len());
            request_body = truncate_utf8(&request_body, rem);
        } else {
            request_body = truncate_utf8(&request_body, half);
            response_body =
                truncate_utf8(&response_body, MAX_PREVIEW_TOTAL_BYTES - request_body.len());
        }
        true
    } else {
        false
    };

    PayloadVaultPreviewResponse {
        request_body,
        response_body,
        request_body_sha256: bundle.request_body_sha256.clone(),
        response_body_sha256: bundle.response_body_sha256.clone(),
        biz_fingerprint,
        served_by,
        truncated,
        original_bytes,
        omitted_base64_paths,
    }
}

async fn lookup_index_or_not_found(
    analytics: &AnalyticsHttpClient,
    lookup_req: &PayloadIndexLookupRequest,
) -> SilentResult<crate::analytics_client::PayloadIndexLookupResponse> {
    let index = analytics
        .lookup_payload_index(lookup_req)
        .await
        .map_err(|e| Box::new(map_analytics_error_silently(&e)))?;
    if !index.found || !index.payload_stored || index.payload_key.is_empty() {
        return Err(Box::new(silent_error(
            StatusCode::NOT_FOUND,
            "PAYLOAD_NOT_FOUND",
            "报文归档不存在",
        )));
    }
    Ok(index)
}

/// 明文预览点查。
pub async fn preview_payload(
    state: &AppState,
    claims: &AdminClaims,
    req: &PayloadVaultLookupRequest,
) -> Response {
    let lookup_req = match validate_lookup_request(req) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let actor = match verify_payload_vault_actor(&state.admin_db, claims).await {
        Ok(a) => a,
        Err(resp) => return *resp,
    };
    if let Err(resp) = step_up::verify_payload_read_window(
        &state.redis,
        &claims.sid,
        &claims.user_id,
        actor.auth_epoch,
    )
    .await
    {
        return *resp;
    }
    let index = match lookup_index_or_not_found(&state.analytics_client, &lookup_req).await {
        Ok(idx) => idx,
        Err(resp) => return *resp,
    };
    let bundle = match load_and_verify_audit_bundle(
        state,
        &lookup_req.tenant_id,
        &index.payload_key,
        Some(&index.request_body_sha256),
        Some(&index.response_body_sha256),
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let preview = build_preview_response(&bundle, index.biz_fingerprint, index.served_by);
    crate::response::ApiResponse::ok(preview).into_response()
}

/// 签发 90 秒一次性加密导出票据（绑定 `sid`、`user_id`、`auth_epoch`）。
pub async fn create_export_ticket(
    state: &AppState,
    claims: &AdminClaims,
    req: &PayloadVaultLookupRequest,
) -> Response {
    let lookup_req = match validate_lookup_request(req) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };
    let actor = match verify_payload_vault_actor(&state.admin_db, claims).await {
        Ok(a) => a,
        Err(resp) => return *resp,
    };
    if let Err(resp) = step_up::verify_payload_read_window(
        &state.redis,
        &claims.sid,
        &claims.user_id,
        actor.auth_epoch,
    )
    .await
    {
        return *resp;
    }
    let index = match lookup_index_or_not_found(&state.analytics_client, &lookup_req).await {
        Ok(idx) => idx,
        Err(resp) => return *resp,
    };

    let ticket_id = uuid::Uuid::new_v4().to_string();
    let record = ExportTicketRecord {
        sid: claims.sid.clone(),
        uid: claims.user_id.clone(),
        auth_epoch: actor.auth_epoch,
        tenant_id: lookup_req.tenant_id,
        product_id: lookup_req.product_id,
        request_id: lookup_req.request_id,
        attempt_order: lookup_req.attempt_order,
        payload_key: index.payload_key,
        biz_fingerprint: index.biz_fingerprint,
    };
    let Ok(encoded) = serde_json::to_vec(&record) else {
        return silent_unavailable(
            "serialize_error",
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "生成导出票据失败",
        );
    };
    if state
        .redis
        .set_ex_bytes(
            &export_ticket_key(&ticket_id),
            &encoded,
            EXPORT_TICKET_TTL_SECS,
        )
        .await
        .is_err()
    {
        return silent_unavailable(
            "redis_error",
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "服务暂不可用",
        );
    }
    crate::response::ApiResponse::ok(PayloadExportTicketResponse {
        export_ticket: ticket_id,
        expires_in_secs: EXPORT_TICKET_TTL_SECS,
    })
    .into_response()
}

fn safe_path_token(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

async fn fetch_cached_report_pdf(
    state: &AppState,
    product_id: &str,
    biz_fingerprint: &str,
    tenant_id: &str,
) -> SilentResult<Option<Vec<u8>>> {
    if biz_fingerprint.trim().is_empty() {
        return Ok(None);
    }
    let row: Option<(String, String)> = sqlx::query_as(
        r"
        SELECT scope_key, pdf_object_key
        FROM mazbri_cbpro.payload_snapshots
        WHERE product_id = $1
          AND biz_fingerprint = $2
          AND scope_key IN ($3, '__shared__')
          AND pdf_status = 'ready'
          AND pdf_object_key IS NOT NULL
        ORDER BY CASE WHEN scope_key = $3 THEN 0 ELSE 1 END
        LIMIT 1
        ",
    )
    .bind(product_id)
    .bind(biz_fingerprint)
    .bind(tenant_id)
    .fetch_optional(&*state.db)
    .await
    .map_err(|_| {
        Box::new(silent_unavailable(
            "db_error",
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "服务暂不可用",
        ))
    })?;

    let Some((snap_scope_key, pdf_key)) = row else {
        return Ok(None);
    };
    let store = state.payload_vault_store.as_ref().ok_or_else(|| {
        Box::new(silent_unavailable(
            "vault_not_configured",
            StatusCode::SERVICE_UNAVAILABLE,
            "VAULT_UNAVAILABLE",
            "归档存储未配置",
        ))
    })?;
    let Some(frame) = store
        .get_object(&pdf_key, MAX_EXPORT_UNCOMPRESSED_BYTES)
        .await
        .map_err(|e| Box::new(map_vault_error_silently(&e)))?
    else {
        return Ok(None);
    };
    let pdf_bytes = state
        .payload_vault_keyring
        .open_envelope(
            VaultAadContext::ReportPdf {
                scope_key: &snap_scope_key,
                object_key: &pdf_key,
            },
            &frame,
            MAX_EXPORT_UNCOMPRESSED_BYTES,
        )
        .await
        .map_err(|e| Box::new(map_vault_error_silently(&e)))?;
    Ok(Some(pdf_bytes))
}

fn build_export_entries(
    bundle: &AuditArchiveBundle,
    cached_pdf: Option<Vec<u8>>,
) -> SilentResult<ExportEntries> {
    let dir_name = format!(
        "call_{}_{}",
        safe_path_token(&bundle.request_id, "record"),
        bundle.attempt_order
    );
    let metadata_bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "request_id": bundle.request_id,
        "tenant_id": bundle.tenant_id,
        "product_id": bundle.product_id,
        "attempt_order": bundle.attempt_order,
        "method": bundle.method,
        "path": bundle.path,
        "query": bundle.query,
        "request_headers": bundle.request_headers,
        "request_body_sha256": bundle.request_body_sha256,
        "status_code": bundle.status_code,
        "response_ct": bundle.response_ct,
        "response_headers": bundle.response_headers,
        "response_body_sha256": bundle.response_body_sha256,
        "served_by": bundle.served_by,
        "recorded_at_unix_ms": bundle.recorded_at_unix_ms,
        "attachments_manifest": bundle.attachments_manifest,
    }))
    .map_err(|_| {
        Box::new(silent_unavailable(
            "serialize_error",
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "导出序列化失败",
        ))
    })?;

    let mut entries: Vec<(String, Vec<u8>)> = vec![
        (format!("{dir_name}/metadata.json"), metadata_bytes),
        (
            format!("{dir_name}/request.json"),
            bundle.request_body.clone(),
        ),
        (
            format!("{dir_name}/response.json"),
            bundle.response_body.clone(),
        ),
    ];

    let mut used_names: HashSet<String> = HashSet::new();
    for att in extract_data_uri_attachments(&bundle.request_body, "request")
        .into_iter()
        .chain(extract_data_uri_attachments(
            &bundle.response_body,
            "response",
        ))
    {
        let base_name = safe_path_token(&att.entry.filename, "attachment.bin");
        let rel = format!("{dir_name}/attachments/{base_name}");
        if used_names.insert(rel.clone()) {
            entries.push((rel, att.bytes));
        }
    }
    if let Some(pdf_bytes) = cached_pdf {
        let mut rel = format!("{dir_name}/attachments/report.pdf");
        if !used_names.insert(rel.clone()) {
            let prefix = &sha256_hex(&pdf_bytes)[..12];
            rel = format!("{dir_name}/attachments/report_{prefix}.pdf");
            used_names.insert(rel.clone());
        }
        entries.push((rel, pdf_bytes));
    }

    let mut sums = String::new();
    let mut total_bytes: usize = 0;
    for (path, content) in &entries {
        total_bytes = total_bytes.saturating_add(content.len());
        if total_bytes > MAX_EXPORT_UNCOMPRESSED_BYTES {
            return fail_silent(silent_unavailable(
                "payload_too_large",
                StatusCode::PAYLOAD_TOO_LARGE,
                "PAYLOAD_TOO_LARGE",
                "导出内容超过 64 MiB 上限",
            ));
        }
        let _ = writeln!(sums, "{}  {path}", sha256_hex(content));
    }
    let sums_bytes = sums.into_bytes();
    total_bytes = total_bytes.saturating_add(sums_bytes.len());
    if total_bytes > MAX_EXPORT_UNCOMPRESSED_BYTES {
        return fail_silent(silent_unavailable(
            "payload_too_large",
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            "导出内容超过 64 MiB 上限",
        ));
    }
    entries.push((format!("{dir_name}/SHA256SUMS.txt"), sums_bytes));
    Ok(ExportEntries {
        dir_name,
        files: entries,
    })
}

fn pack_ae2_zip_blocking(
    entries: Vec<(String, Vec<u8>)>,
    password: Zeroizing<String>,
) -> Result<Vec<u8>, String> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .with_aes_encryption(AesMode::Aes256, password.as_str());
    for (path, data) in entries {
        writer.start_file(&path, opts).map_err(|e| e.to_string())?;
        writer.write_all(&data).map_err(|e| e.to_string())?;
    }
    let finished = writer.finish().map_err(|e| e.to_string())?;
    drop(password);
    Ok(finished.into_inner())
}

struct ExportPrecheckDeps<'a> {
    admin_db: &'a PgPool,
    redis: &'a RedisClient,
    export_semaphore: &'a Arc<Semaphore>,
}

async fn consume_export_ticket(
    redis: &RedisClient,
    claims: &AdminClaims,
    ticket_trimmed: &str,
) -> SilentResult<ExportTicketRecord> {
    let raw_ticket = match redis
        .get_del_bytes(&export_ticket_key(ticket_trimmed))
        .await
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(Box::new(silent_error(
                StatusCode::FORBIDDEN,
                "TICKET_INVALID_OR_EXPIRED",
                "导出票据无效或已过期",
            )));
        }
        Err(_) => {
            return fail_silent(silent_unavailable(
                "redis_error",
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "服务暂不可用",
            ));
        }
    };
    let Ok(ticket) = serde_json::from_slice::<ExportTicketRecord>(&raw_ticket) else {
        return Err(Box::new(silent_error(
            StatusCode::FORBIDDEN,
            "TICKET_INVALID_OR_EXPIRED",
            "导出票据无效或已过期",
        )));
    };
    if !ticket_matches_claims(&ticket, claims) {
        return Err(Box::new(silent_error(
            StatusCode::FORBIDDEN,
            "TICKET_INVALID_OR_EXPIRED",
            "导出票据无效或已过期",
        )));
    }
    Ok(ticket)
}

async fn precheck_and_consume_export_ticket(
    deps: &ExportPrecheckDeps<'_>,
    claims: &AdminClaims,
    req: &PayloadExportRequest,
) -> SilentResult<(ExportTicketRecord, OwnedSemaphorePermit)> {
    let char_count = req.password.chars().count();
    if !(8..=128).contains(&char_count) {
        return fail_silent(silent_error(
            StatusCode::BAD_REQUEST,
            "INVALID_PASSWORD",
            "密码长度必须在 8 到 128 个字符之间",
        ));
    }
    let ticket_trimmed = req.export_ticket.trim();
    if uuid::Uuid::parse_str(ticket_trimmed).is_err() {
        return fail_silent(silent_error(
            StatusCode::FORBIDDEN,
            "TICKET_INVALID_OR_EXPIRED",
            "导出票据无效或已过期",
        ));
    }
    let Ok(permit) = deps.export_semaphore.clone().try_acquire_owned() else {
        return fail_silent(silent_error(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "导出并发已满，请稍后重试",
        ));
    };
    let actor = verify_payload_vault_actor(deps.admin_db, claims).await?;
    let ticket = consume_export_ticket(deps.redis, claims, ticket_trimmed).await?;
    if actor.auth_epoch != ticket.auth_epoch {
        return fail_silent(silent_forbidden());
    }
    Ok((ticket, permit))
}

fn ticket_matches_claims(ticket: &ExportTicketRecord, claims: &AdminClaims) -> bool {
    ticket.sid == claims.sid && ticket.uid == claims.user_id
}

/// 原子核销导出票据并生成 `WinZip` AE-2 (AES-256) 加密 ZIP 包。
pub async fn export_encrypted_zip(
    state: &AppState,
    claims: &AdminClaims,
    req: PayloadExportRequest,
) -> Response {
    let deps = ExportPrecheckDeps {
        admin_db: &state.admin_db,
        redis: &state.redis,
        export_semaphore: &state.payload_export_semaphore,
    };
    let (ticket, _permit) = match precheck_and_consume_export_ticket(&deps, claims, &req).await {
        Ok(ok) => ok,
        Err(resp) => return *resp,
    };
    let bundle = match load_and_verify_audit_bundle(
        state,
        &ticket.tenant_id,
        &ticket.payload_key,
        None,
        None,
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let cached_pdf = match fetch_cached_report_pdf(
        state,
        &ticket.product_id,
        &ticket.biz_fingerprint,
        &ticket.tenant_id,
    )
    .await
    {
        Ok(pdf) => pdf,
        Err(resp) => return *resp,
    };
    let built = match build_export_entries(&bundle, cached_pdf) {
        Ok(built) => built,
        Err(resp) => return *resp,
    };
    let password = req.password;
    let files = built.files;
    let Ok(Ok(Ok(zip_bytes))) = mazbri_core::panic_policy::spawn_blocking_recoverable(move || {
        pack_ae2_zip_blocking(files, password)
    })
    .await
    else {
        return silent_unavailable(
            "zip_error",
            StatusCode::INTERNAL_SERVER_ERROR,
            "EXPORT_FAILED",
            "生成加密归档失败",
        );
    };

    let disposition = format!("attachment; filename=\"{}.zip\"", built.dir_name);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, zip_bytes.len())
        .body(Body::from(zip_bytes))
        .unwrap_or_else(|_| {
            silent_unavailable(
                "response_build_error",
                StatusCode::INTERNAL_SERVER_ERROR,
                "EXPORT_FAILED",
                "构建响应失败",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use mazbri_payload_vault::AttachmentManifestEntry;
    use std::collections::BTreeMap;
    use std::io::Read;

    fn sample_bundle(req_bytes: Vec<u8>, resp_bytes: Vec<u8>) -> AuditArchiveBundle {
        let mut bundle = AuditArchiveBundle {
            request_id: "req-123".to_string(),
            tenant_id: "t-1".to_string(),
            product_id: "8000000001".to_string(),
            attempt_order: 1,
            method: "POST".to_string(),
            path: "/v1/verify".to_string(),
            query: String::new(),
            request_headers: BTreeMap::new(),
            request_body_sha256: sha256_hex(&req_bytes),
            request_body: req_bytes,
            status_code: 200,
            response_ct: "application/json".to_string(),
            response_headers: BTreeMap::new(),
            response_body_sha256: sha256_hex(&resp_bytes),
            response_body: resp_bytes,
            served_by: "upstream".to_string(),
            recorded_at_unix_ms: 1_767_225_600_000,
            attachments_manifest: Vec::<AttachmentManifestEntry>::new(),
        };
        bundle.populate_attachments_manifest();
        bundle
    }

    #[test]
    fn preview_omits_large_base64_and_caps_total_to_64kib() {
        let large_b64 = "A".repeat(5000);
        let raw_b64 = STANDARD.encode(vec![0xABu8; 4096]);
        let req_bytes = serde_json::to_vec(&serde_json::json!({
            "photo": format!("data:image/png;base64,{large_b64}"),
            "raw_blob": raw_b64,
            "name": "ok"
        }))
        .expect("req json");
        let big_text = "hello world! ".repeat(6000);
        let resp_bytes = serde_json::to_vec(&serde_json::json!({
            "payload": big_text
        }))
        .expect("resp json");
        let bundle = sample_bundle(req_bytes, resp_bytes);

        let preview = build_preview_response(&bundle, "fp-1".to_string(), "upstream".to_string());
        assert_eq!(
            preview.omitted_base64_paths,
            vec!["request.photo", "request.raw_blob"]
        );
        assert!(preview.request_body.contains("[OMITTED_BASE64:"));
        assert!(preview.truncated);
        assert!(
            preview.request_body.len() + preview.response_body.len() <= MAX_PREVIEW_TOTAL_BYTES
        );
        assert_eq!(preview.request_body_sha256, bundle.request_body_sha256);
        assert_eq!(preview.response_body_sha256, bundle.response_body_sha256);
    }

    #[test]
    fn actor_policy_and_export_ticket_binding_checks() {
        use crate::repositories::admin::AdminMfaFlags;
        let claims = AdminClaims {
            iss: "test".into(),
            aud: None,
            sub: "u".into(),
            user_id: uuid::Uuid::nil().to_string(),
            role: "R_FINANCE".into(),
            iat: 0,
            exp: i64::MAX,
            jti: None,
            token_type: None,
            sid: "00000000-0000-4000-8000-000000000001".into(),
            sxp: Some(i64::MAX),
            auth_epoch: 3,
            revoked_epoch: 0,
        };
        let row = admin_repo::PayloadVaultActorRow {
            role: "R_FINANCE".into(),
            is_active: true,
            mfa: AdminMfaFlags {
                mfa_enabled: true,
                mfa_required: true,
            },
            payload_access_enabled: true,
            auth_epoch: 3,
        };
        assert!(is_payload_vault_actor_allowed(&row, &claims));

        let mut no_perm = row.clone();
        no_perm.payload_access_enabled = false;
        assert!(!is_payload_vault_actor_allowed(&no_perm, &claims));

        let mut no_mfa_req = row.clone();
        no_mfa_req.mfa.mfa_required = false;
        assert!(!is_payload_vault_actor_allowed(&no_mfa_req, &claims));

        let mut stale_epoch = row;
        stale_epoch.auth_epoch = 4;
        assert!(!is_payload_vault_actor_allowed(&stale_epoch, &claims));

        let super_claims = AdminClaims {
            role: ROLE_SUPER_ADMIN.into(),
            ..claims.clone()
        };
        let super_row = admin_repo::PayloadVaultActorRow {
            role: ROLE_SUPER_ADMIN.into(),
            is_active: true,
            mfa: AdminMfaFlags {
                mfa_enabled: true,
                mfa_required: false,
            },
            payload_access_enabled: false,
            auth_epoch: 3,
        };
        assert!(is_payload_vault_actor_allowed(&super_row, &super_claims));

        let ticket = ExportTicketRecord {
            sid: claims.sid.clone(),
            uid: claims.user_id.clone(),
            auth_epoch: 3,
            tenant_id: "t-1".into(),
            product_id: "p-1".into(),
            request_id: "r-1".into(),
            attempt_order: 1,
            payload_key: "k".into(),
            biz_fingerprint: String::new(),
        };
        assert!(ticket_matches_claims(&ticket, &claims));
        let other_user = AdminClaims {
            user_id: "00000000-0000-4000-8000-000000000099".into(),
            ..claims.clone()
        };
        assert!(!ticket_matches_claims(&ticket, &other_user));
        let other_sid = AdminClaims {
            sid: "00000000-0000-4000-8000-000000000002".into(),
            ..claims
        };
        assert!(!ticket_matches_claims(&ticket, &other_sid));
    }

    #[test]
    fn ae2_zip_roundtrip_verifies_password_attachments_and_sha256sums() {
        let pdf_raw = b"%PDF-1.4\nhello report pdf\n";
        let req_bytes = serde_json::to_vec(&serde_json::json!({
            "doc": format!("data:application/pdf;base64,{}", STANDARD.encode(b"%PDF-req"))
        }))
        .expect("req");
        let resp_bytes = br#"{"code":0,"result":"ok"}"#.to_vec();
        let bundle = sample_bundle(req_bytes, resp_bytes);

        let built = build_export_entries(&bundle, Some(pdf_raw.to_vec())).expect("entries");
        assert_eq!(built.dir_name, "call_req-123_1");

        let password = Zeroizing::new("StrongPass!987".to_string());
        let zip_bytes = pack_ae2_zip_blocking(built.files, password).expect("pack ae2 zip");

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).expect("open encrypted zip");
        // Wrong password must fail.
        assert!(
            archive
                .by_name_decrypt(&format!("{}/metadata.json", built.dir_name), b"wrong-pass")
                .is_err()
        );

        let mut sums_text = String::new();
        {
            let mut sums_file = archive
                .by_name_decrypt(
                    &format!("{}/SHA256SUMS.txt", built.dir_name),
                    b"StrongPass!987",
                )
                .expect("decrypt SHA256SUMS.txt");
            sums_file.read_to_string(&mut sums_text).expect("read sums");
        }
        let lines: Vec<&str> = sums_text.lines().collect();
        assert!(lines.len() >= 5);
        for line in lines {
            let (expected_hash, path) = line.split_once("  ").expect("sha256 line format");
            let mut f = archive
                .by_name_decrypt(path, b"StrongPass!987")
                .unwrap_or_else(|e| panic!("decrypt {path}: {e}"));
            let mut content = Vec::new();
            f.read_to_end(&mut content).expect("read entry");
            assert_eq!(
                sha256_hex(&content),
                expected_hash,
                "hash mismatch for {path}"
            );
        }
        assert!(sums_text.contains("attachments/report.pdf"));
    }

    async fn read_resp_command<R>(reader: &mut R) -> Option<Vec<String>>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};

        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await.ok()?;
            let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            reader.read_exact(&mut buf).await.ok()?;
            items.push(String::from_utf8_lossy(&buf[..len]).into_owned());
        }
        Some(items)
    }

    async fn counting_mock_redis() -> (
        RedisClient,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let getdel_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&getdel_calls);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind counting redis");
        let addr = listener.local_addr().expect("redis addr");
        let handle = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let (rd, mut wr) = socket.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        let reply: &[u8] = if cmd.eq_ignore_ascii_case("HELLO") {
                            b"-NOPROTO unsupported protocol version\r\n"
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            b"+PONG\r\n"
                        } else if cmd.eq_ignore_ascii_case("GETDEL") {
                            counter.fetch_add(1, Ordering::SeqCst);
                            b"-ERR simulated\r\n"
                        } else {
                            b"+OK\r\n"
                        };
                        if wr.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let redis = RedisClient::connect(&format!("redis://{addr}"))
            .await
            .expect("connect mock redis");
        (redis, getdel_calls, handle)
    }

    #[tokio::test]
    async fn export_precheck_rejects_429_and_actor_errors_without_burning_ticket() {
        use std::sync::atomic::Ordering;

        let (redis, getdel_calls, redis_task) = counting_mock_redis().await;
        // Closed ephemeral port ensures Postgres fails fast with 503 without network stalls.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let closed_port = closed_listener.local_addr().expect("closed addr").port();
        drop(closed_listener);
        let admin_db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&format!("postgres://u:p@127.0.0.1:{closed_port}/db"))
            .expect("lazy pg pool");

        let claims = AdminClaims {
            iss: "test".into(),
            aud: None,
            sub: "u".into(),
            user_id: "00000000-0000-4000-8000-000000000010".into(),
            role: ROLE_SUPER_ADMIN.into(),
            iat: 0,
            exp: i64::MAX,
            jti: None,
            token_type: Some("access".into()),
            sid: "00000000-0000-4000-8000-000000000001".into(),
            sxp: Some(i64::MAX / 4),
            auth_epoch: 3,
            revoked_epoch: 0,
        };
        let valid_req = PayloadExportRequest {
            export_ticket: "00000000-0000-4000-8000-0000000000ff".into(),
            password: Zeroizing::new("StrongPass!987".to_string()),
        };

        // 1. Saturated export semaphore (429) must NOT call GETDEL.
        let semaphore = Arc::new(Semaphore::new(1));
        let held_permit = semaphore.clone().try_acquire_owned().expect("hold permit");
        let deps = ExportPrecheckDeps {
            admin_db: &admin_db,
            redis: &redis,
            export_semaphore: &semaphore,
        };
        let err_429 = precheck_and_consume_export_ticket(&deps, &claims, &valid_req)
            .await
            .expect_err("saturated semaphore should return 429");
        assert_eq!(err_429.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(getdel_calls.load(Ordering::SeqCst), 0);
        drop(held_permit);

        // 2. Failing actor lookup (503) must NOT call GETDEL.
        let err_503 = precheck_and_consume_export_ticket(&deps, &claims, &valid_req)
            .await
            .expect_err("unreachable admin_db should fail actor precheck");
        assert_eq!(err_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(getdel_calls.load(Ordering::SeqCst), 0);

        // 3. Invalid password (400) and invalid ticket UUID (403) must NOT call GETDEL.
        let short_pw_req = PayloadExportRequest {
            export_ticket: valid_req.export_ticket.clone(),
            password: Zeroizing::new("short".to_string()),
        };
        let err_400 = precheck_and_consume_export_ticket(&deps, &claims, &short_pw_req)
            .await
            .expect_err("short password should return 400");
        assert_eq!(err_400.status(), StatusCode::BAD_REQUEST);
        assert_eq!(getdel_calls.load(Ordering::SeqCst), 0);

        let bad_uuid_req = PayloadExportRequest {
            export_ticket: "not-a-uuid".into(),
            password: Zeroizing::new("StrongPass!987".to_string()),
        };
        let err_403 = precheck_and_consume_export_ticket(&deps, &claims, &bad_uuid_req)
            .await
            .expect_err("malformed ticket should return 403");
        assert_eq!(err_403.status(), StatusCode::FORBIDDEN);
        assert_eq!(getdel_calls.load(Ordering::SeqCst), 0);

        // 4. Sanity check: consume_export_ticket itself actually issues GETDEL to mock Redis.
        let err_redis = consume_export_ticket(&redis, &claims, &valid_req.export_ticket)
            .await
            .expect_err("mock redis returns -ERR");
        assert_eq!(err_redis.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(getdel_calls.load(Ordering::SeqCst), 1);

        redis_task.abort();
    }

    async fn read_resp_command_bytes<R>(reader: &mut R) -> Option<Vec<Vec<u8>>>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};

        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await.ok()?;
            let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            reader.read_exact(&mut buf).await.ok()?;
            buf.truncate(len);
            items.push(buf);
        }
        Some(items)
    }

    async fn stateful_mock_redis() -> (RedisClient, tokio::task::JoinHandle<()>) {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tokio::io::AsyncWriteExt;

        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stateful redis");
        let addr = listener.local_addr().expect("redis addr");
        let handle = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let (rd, mut wr) = socket.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command_bytes(&mut reader).await {
                        let cmd = args
                            .first()
                            .map_or_default(|b| String::from_utf8_lossy(b).into_owned());
                        let reply: Vec<u8> = if cmd.eq_ignore_ascii_case("HELLO") {
                            b"-NOPROTO unsupported protocol version\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            b"+PONG\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("SET") && args.len() >= 3 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            let val = args[2].clone();
                            store.lock().expect("lock").insert(key, val);
                            b"+OK\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("SETEX") && args.len() >= 4 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            let val = args[3].clone();
                            store.lock().expect("lock").insert(key, val);
                            b"+OK\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("GET") && args.len() >= 2 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            let maybe = store.lock().expect("lock").get(&key).cloned();
                            if let Some(val) = maybe {
                                let mut out = format!("${}\r\n", val.len()).into_bytes();
                                out.extend_from_slice(&val);
                                out.extend_from_slice(b"\r\n");
                                out
                            } else {
                                b"$-1\r\n".to_vec()
                            }
                        } else if cmd.eq_ignore_ascii_case("GETDEL") && args.len() >= 2 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            let maybe = store.lock().expect("lock").remove(&key);
                            if let Some(val) = maybe {
                                let mut out = format!("${}\r\n", val.len()).into_bytes();
                                out.extend_from_slice(&val);
                                out.extend_from_slice(b"\r\n");
                                out
                            } else {
                                b"$-1\r\n".to_vec()
                            }
                        } else if cmd.eq_ignore_ascii_case("DEL") {
                            let mut guard = store.lock().expect("lock");
                            let mut deleted = 0usize;
                            for raw_k in args.iter().skip(1) {
                                let k = String::from_utf8_lossy(raw_k).into_owned();
                                if guard.remove(&k).is_some() {
                                    deleted += 1;
                                }
                            }
                            format!(":{deleted}\r\n").into_bytes()
                        } else {
                            b"+OK\r\n".to_vec()
                        };
                        if wr.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let redis = RedisClient::connect(&format!("redis://{addr}"))
            .await
            .expect("connect stateful mock redis");
        (redis, handle)
    }

    async fn response_json_body(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read response body");
        serde_json::from_slice(&bytes).expect("parse response json")
    }

    #[tokio::test]
    async fn export_ticket_getdel_replay_and_uid_sid_mismatch_return_403_ticket_invalid() {
        let (redis, redis_task) = stateful_mock_redis().await;
        let claims = AdminClaims {
            iss: "test".into(),
            aud: None,
            sub: "u".into(),
            user_id: "00000000-0000-4000-8000-000000000010".into(),
            role: ROLE_SUPER_ADMIN.into(),
            iat: 0,
            exp: i64::MAX,
            jti: None,
            token_type: Some("access".into()),
            sid: "00000000-0000-4000-8000-000000000001".into(),
            sxp: Some(i64::MAX / 4),
            auth_epoch: 3,
            revoked_epoch: 0,
        };
        let record = ExportTicketRecord {
            sid: claims.sid.clone(),
            uid: claims.user_id.clone(),
            auth_epoch: 3,
            tenant_id: "tenant-a".into(),
            product_id: "8000000001".into(),
            request_id: "req-1".into(),
            attempt_order: 1,
            payload_key: "v1/audit/tenant-a/8000000001/20261217/req-1_1.mzpv".into(),
            biz_fingerprint: "a".repeat(64),
        };
        let encoded = serde_json::to_vec(&record).expect("encode ticket");

        // 1. First GETDEL succeeds; 2nd replay gets None -> 403 TICKET_INVALID_OR_EXPIRED.
        let ticket_replay = "00000000-0000-4000-8000-000000000101";
        redis
            .set_ex_bytes(&export_ticket_key(ticket_replay), &encoded, 90)
            .await
            .expect("seed ticket");
        let consumed = consume_export_ticket(&redis, &claims, ticket_replay)
            .await
            .expect("first consume succeeds");
        assert_eq!(consumed, record);

        let replay_err = consume_export_ticket(&redis, &claims, ticket_replay)
            .await
            .expect_err("second replay must fail");
        assert_eq!(replay_err.status(), StatusCode::FORBIDDEN);
        let replay_json = response_json_body(*replay_err).await;
        assert_eq!(replay_json["code"], "TICKET_INVALID_OR_EXPIRED");

        // 2. uid mismatch is rejected with 403 TICKET_INVALID_OR_EXPIRED (and burns ticket).
        let ticket_uid = "00000000-0000-4000-8000-000000000102";
        redis
            .set_ex_bytes(&export_ticket_key(ticket_uid), &encoded, 90)
            .await
            .expect("seed ticket uid");
        let wrong_uid = AdminClaims {
            user_id: "00000000-0000-4000-8000-000000000099".into(),
            ..claims.clone()
        };
        let uid_err = consume_export_ticket(&redis, &wrong_uid, ticket_uid)
            .await
            .expect_err("uid mismatch must fail");
        assert_eq!(uid_err.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json_body(*uid_err).await["code"],
            "TICKET_INVALID_OR_EXPIRED"
        );
        // Original owner also fails because GETDEL already consumed it.
        assert_eq!(
            consume_export_ticket(&redis, &claims, ticket_uid)
                .await
                .expect_err("ticket burned on mismatch")
                .status(),
            StatusCode::FORBIDDEN
        );

        // 3. sid mismatch is rejected with 403 TICKET_INVALID_OR_EXPIRED.
        let session_mismatch_ticket = "00000000-0000-4000-8000-000000000103";
        redis
            .set_ex_bytes(&export_ticket_key(session_mismatch_ticket), &encoded, 90)
            .await
            .expect("seed ticket sid");
        let wrong_session_claims = AdminClaims {
            sid: "00000000-0000-4000-8000-000000000002".into(),
            ..claims
        };
        let sid_err = consume_export_ticket(&redis, &wrong_session_claims, session_mismatch_ticket)
            .await
            .expect_err("sid mismatch must fail");
        assert_eq!(sid_err.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json_body(*sid_err).await["code"],
            "TICKET_INVALID_OR_EXPIRED"
        );

        redis_task.abort();
    }

    #[tokio::test]
    async fn build_export_entries_enforces_exact_64mib_limit_vs_64mib_plus_1_413() {
        let probe = sample_bundle(Vec::new(), b"x".to_vec());
        let probe_built = build_export_entries(&probe, None).expect("probe entries");
        let fixed_overhead: usize = probe_built
            .files
            .iter()
            .filter(|(name, _)| !name.ends_with("/response.json"))
            .map(|(_, data)| data.len())
            .sum();

        let exact_resp_len = MAX_EXPORT_UNCOMPRESSED_BYTES - fixed_overhead;
        let exact_bundle = sample_bundle(Vec::new(), vec![b'A'; exact_resp_len]);
        let exact_built =
            build_export_entries(&exact_bundle, None).expect("exact 64 MiB must succeed");
        let exact_total: usize = exact_built.files.iter().map(|(_, data)| data.len()).sum();
        assert_eq!(exact_total, MAX_EXPORT_UNCOMPRESSED_BYTES);

        let over_bundle = sample_bundle(Vec::new(), vec![b'A'; exact_resp_len + 1]);
        let err_413 = build_export_entries(&over_bundle, None)
            .err()
            .expect("64 MiB + 1 must fail with 413");
        assert_eq!(err_413.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let err_json = response_json_body(*err_413).await;
        assert_eq!(err_json["code"], "PAYLOAD_TOO_LARGE");

        let direct_over = sample_bundle(Vec::new(), vec![b'B'; MAX_EXPORT_UNCOMPRESSED_BYTES + 1]);
        let direct_err = build_export_entries(&direct_over, None)
            .err()
            .expect("single response > 64 MiB must fail with 413");
        assert_eq!(direct_err.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn classify_step_up_factor_supports_8_digit_totp_and_rejects_malformed_backup_code() {
        assert_eq!(
            classify_step_up_factor("12345678", 8),
            Ok((Some("12345678"), None))
        );
        assert_eq!(
            classify_step_up_factor(" 123456 ", 6),
            Ok((Some("123456"), None))
        );
        assert_eq!(
            classify_step_up_factor("abcd2345", 8),
            Ok((None, Some("ABCD2345".to_string())))
        );
        // 6-digit numeric code under 8-digit TOTP policy must fail format check immediately
        // instead of entering Argon2id backup-code verification.
        assert!(classify_step_up_factor("123456", 8).is_err());
        assert!(classify_step_up_factor("invalid!", 6).is_err());
    }
}
