use super::{
    AdminClaims, ApiError, AppState, AuditAction, AuditResourceType, CertificateLookup,
    ConnectInfo, FORBIDDEN_CERT, IntoResponse, Method, Path, Request, Response, State,
    can_manage_certificates, create_audit_log, enrich_audit_details, extract_client_ip,
    extract_user_id, forbidden, get_cert_proxy_config, info, json, lookup_certificate,
    parse_json_body, proxy_request, read_proxy_body, require_license_issuance,
};

pub async fn list_certificate_subjects_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let config = get_cert_proxy_config(&state);
    proxy_request(
        &state.cert_http_client,
        &config,
        request,
        "/certificates/subjects",
        Method::GET,
        Some(addr),
    )
    .await
}
pub async fn get_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let config = get_cert_proxy_config(&state);
    proxy_request(
        &state.cert_http_client,
        &config,
        request,
        &format!("/certificates/{id}"),
        Method::GET,
        Some(addr),
    )
    .await
}
pub async fn get_auto_renewal_config_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let config = get_cert_proxy_config(&state);
    proxy_request(
        &state.cert_http_client,
        &config,
        request,
        &format!("/certificates/{id}/auto-renewal"),
        Method::GET,
        Some(addr),
    )
    .await
}
pub async fn get_full_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let config = get_cert_proxy_config(&state);
    match lookup_certificate(&state.cert_http_client, &config, id).await {
        CertificateLookup::Present => {}
        CertificateLookup::Missing => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({
                    "success": false,
                    "error": "certificate not found",
                })),
            )
                .into_response();
        }
        CertificateLookup::Unavailable => {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "success": false,
                    "error": "证书服务不可用",
                })),
            )
                .into_response();
        }
    }
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Certificate,
    )
    .await
    {
        return (*response).into_response();
    }
    let config = get_cert_proxy_config(&state);
    proxy_request(
        &state.cert_http_client,
        &config,
        request,
        &format!("/certificates/{id}/full"),
        Method::GET,
        Some(addr),
    )
    .await
}
pub async fn get_ca_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let config = get_cert_proxy_config(&state);
    proxy_request(
        &state.cert_http_client,
        &config,
        request,
        "/ca",
        Method::GET,
        Some(addr),
    )
    .await
}
pub async fn configure_auto_renewal_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> impl IntoResponse {
    if !can_manage_certificates(&claims) {
        return forbidden(FORBIDDEN_CERT);
    }
    info!(
        "Admin {} configuring auto-renewal for certificate {}",
        claims.sub, id
    );
    if let Err(error) = require_license_issuance(&state).await {
        return error.into_response();
    }
    let (parts, body) = request.into_parts();
    let body_bytes = match read_proxy_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return (*response).into_response(),
    };
    if serde_json::from_slice::<serde_json::Value>(&body_bytes).is_err() {
        return ApiError::validation("请求体不是合法 JSON".to_string()).into_response();
    }
    let config = get_cert_proxy_config(&state);
    match lookup_certificate(&state.cert_http_client, &config, id).await {
        CertificateLookup::Present => {}
        CertificateLookup::Missing => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({
                    "success": false,
                    "error": "certificate not found",
                })),
            )
                .into_response();
        }
        CertificateLookup::Unavailable => {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({
                    "success": false,
                    "error": "证书服务不可用",
                })),
            )
                .into_response();
        }
    }
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Certificate,
    )
    .await
    {
        return (*response).into_response();
    }
    let client_ip = extract_client_ip(&parts.headers, Some(addr));
    let audit_details = enrich_audit_details(
        parse_json_body(&body_bytes),
        client_ip.as_deref(),
        |details| {
            details.insert("certificate_id".to_string(), json!(id));
        },
    );
    let response = proxy_request(
        &state.cert_http_client,
        &config,
        Request::from_parts(parts, axum::body::Body::from(body_bytes)),
        &format!("/certificates/{id}/auto-renewal"),
        Method::PUT,
        Some(addr),
    )
    .await;
    if response.status().is_success()
        && let Ok(audit_user_id) = extract_user_id(&claims)
    {
        state.audit.log(create_audit_log(
            audit_user_id,
            AuditAction::CertificateAutoRenewalUpdate,
            AuditResourceType::Certificate,
            Some(id.to_string()),
            Some(audit_details),
            client_ip,
        ));
    }
    response
}
struct CertIdAuditSpec {
    path_prefix: &'static str,
    audit_action: AuditAction,
    log_verb: &'static str,
}

async fn proxy_cert_id_action_with_audit(
    state: AppState,
    claims: axum::Extension<AdminClaims>,
    addr: std::net::SocketAddr,
    id: uuid::Uuid,
    request: Request,
    spec: CertIdAuditSpec,
) -> Result<Response, ApiError> {
    if !can_manage_certificates(&claims) {
        return Err(ApiError::Forbidden);
    }
    info!("Admin {} {} certificate {}", claims.sub, spec.log_verb, id);
    require_license_issuance(&state).await?;
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Certificate,
    )
    .await
    {
        return Ok(*response);
    }
    let client_ip = extract_client_ip(request.headers(), Some(addr));
    let config = get_cert_proxy_config(&state);
    let resolved_path = format!("{}/{id}", spec.path_prefix);
    let response = proxy_request(
        &state.cert_http_client,
        &config,
        request,
        &resolved_path,
        Method::POST,
        Some(addr),
    )
    .await;
    if response.status().is_success() {
        let audit_user_id = extract_user_id(&claims)?;
        state.audit.log(create_audit_log(
            audit_user_id,
            spec.audit_action,
            AuditResourceType::Certificate,
            id.to_string(),
            Some(serde_json::json!({ "certificate_id": id })),
            client_ip,
        ));
    }
    Ok(response)
}

pub async fn renew_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> Result<Response, ApiError> {
    proxy_cert_id_action_with_audit(
        state,
        claims,
        addr,
        id,
        request,
        CertIdAuditSpec {
            path_prefix: "/renew",
            audit_action: AuditAction::CertificateRenew,
            log_verb: "renewing",
        },
    )
    .await
}

pub async fn revoke_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Path(id): Path<uuid::Uuid>,
    request: Request,
) -> Result<Response, ApiError> {
    proxy_cert_id_action_with_audit(
        state,
        claims,
        addr,
        id,
        request,
        CertIdAuditSpec {
            path_prefix: "/revoke",
            audit_action: AuditAction::CertificateRevoke,
            log_verb: "revoking",
        },
    )
    .await
}
pub async fn issue_certificate_proxy(
    State(state): State<AppState>,
    claims: axum::Extension<AdminClaims>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    request: Request,
) -> Result<Response, ApiError> {
    if !can_manage_certificates(&claims) {
        return Err(ApiError::Forbidden);
    }
    info!("Admin {} issuing certificate", claims.sub);
    require_license_issuance(&state).await?;
    let (parts, body) = request.into_parts();
    let body_bytes = match read_proxy_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return Ok(*response),
    };
    if serde_json::from_slice::<serde_json::Value>(&body_bytes).is_err() {
        return Err(ApiError::validation("请求体不是合法 JSON".to_string()));
    }
    if let Err(response) = crate::handlers::mfa_guard::require_category(
        &state,
        &claims,
        crate::services::mfa::Category::Certificate,
    )
    .await
    {
        return Ok(*response);
    }
    let client_ip = extract_client_ip(&parts.headers, Some(addr));
    let audit_details = enrich_audit_details(
        parse_json_body(&body_bytes),
        client_ip.as_deref(),
        |details| {
            details
                .entry("action".to_string())
                .or_insert_with(|| json!("issue"));
        },
    );
    let config = get_cert_proxy_config(&state);
    let response = proxy_request(
        &state.cert_http_client,
        &config,
        Request::from_parts(parts, axum::body::Body::from(body_bytes)),
        "/issue",
        Method::POST,
        Some(addr),
    )
    .await;
    if response.status().is_success() {
        let audit_user_id = extract_user_id(&claims)?;
        state.audit.log(create_audit_log(
            audit_user_id,
            AuditAction::CertificateIssue,
            AuditResourceType::Certificate,
            None::<String>,
            Some(audit_details),
            client_ip,
        ));
    }
    Ok(response)
}
