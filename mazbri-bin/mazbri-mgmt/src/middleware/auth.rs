use super::admin_token::{self, TokenKind, TokenRejection};
use crate::audit::AuditErrorInfo;
use axum::{
    Extension,
    extract::{MatchedPath, Request},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use mazbri_auth::JwtKeyManager;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::RedisClient;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;
use tracing::info;

/// `HttpOnly` access-token cookie (browser session; not readable by JS).
pub const ACCESS_COOKIE: &str = "mazbri_at";
/// `HttpOnly` refresh-token cookie.
pub const REFRESH_COOKIE: &str = "mazbri_rt";
const DEFAULT_REFRESH_MAX_AGE_SECS: u64 = 604_800;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminClaims {
    pub iss: String,
    /// 令牌用途对应的受众（见 [`super::admin_token::TokenKind::audience`]）；旧令牌缺失。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    pub sub: String,
    pub user_id: String,
    pub role: String,
    pub iat: i64,
    pub exp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// 密码验证成功时生成的会话号。缺失即解码失败。
    pub sid: String,
    /// 会话绝对到期（刷新令牌 `exp`）。只有临时令牌可以省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sxp: Option<i64>,
    /// 签发时的账号认证纪元，用于与 `admin_users.auth_epoch` 实时核验。
    #[serde(default)]
    pub auth_epoch: i64,
    /// 签发时的安全吊销纪元，用于与 `admin_users.revoked_epoch` 实时核验（仅安全事件递增）。
    #[serde(default)]
    pub revoked_epoch: i64,
}
#[derive(Clone)]
pub struct AdminAuthState {
    pub jwt_secret: String,
    pub redis: Arc<RedisClient>,
    pub admin_db: Option<Arc<PgPool>>,
    pub password_policy_cache: Option<Arc<crate::services::PasswordPolicyCache>>,
}

const SUBJECT_STATE_CACHE_TTL_SECS: usize = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAdminSubjectState {
    pub role: String,
    pub is_active: bool,
    pub locked_until_ts: Option<i64>,
    pub force_password_reset: bool,
    #[serde(default)]
    pub password_changed_at_ts: i64,
    #[serde(default)]
    pub mfa_locked_until_ts: Option<i64>,
    pub auth_epoch: i64,
    #[serde(default)]
    pub revoked_epoch: i64,
}

#[must_use]
pub fn admin_subject_state_key(user_id: uuid::Uuid) -> String {
    format!("admin:subject_state:{user_id}")
}

/// 主动失效指定管理员的会话状态短缓存，保证禁用/删除/降权/改密秒级生效。
pub async fn invalidate_admin_subject_state(redis: &RedisClient, user_id: uuid::Uuid) {
    if let Err(error) = redis.del(&admin_subject_state_key(user_id)).await {
        tracing::warn!(
            user_id = %user_id,
            error = %error,
            "Failed to delete admin subject state cache key"
        );
    }
}

#[must_use]
pub fn evaluate_access_subject_state(
    state: &CachedAdminSubjectState,
    claims: &AdminClaims,
    now_ts: i64,
    password_policy: Option<&crate::services::PasswordPolicy>,
) -> bool {
    if !state.is_active {
        return false;
    }
    if state.role != ROLE_SUPER_ADMIN && state.locked_until_ts.is_some_and(|until| until > now_ts) {
        return false;
    }
    if state
        .mfa_locked_until_ts
        .is_some_and(|until| until > now_ts)
    {
        return false;
    }
    if state.force_password_reset {
        return false;
    }
    if state.auth_epoch != claims.auth_epoch || state.revoked_epoch != claims.revoked_epoch {
        return false;
    }
    if let Some(policy) = password_policy
        && state.password_changed_at_ts > 0
        && let Some(changed_at) = chrono::DateTime::from_timestamp(state.password_changed_at_ts, 0)
    {
        let (expired, _, _) = policy.check_password_expiry(Some(changed_at));
        if expired {
            return false;
        }
    }
    state.role == claims.role
}

async fn load_or_fetch_subject_state(
    pool: &PgPool,
    redis: &RedisClient,
    user_id: uuid::Uuid,
) -> Result<Option<CachedAdminSubjectState>, sqlx::Error> {
    let key = admin_subject_state_key(user_id);
    if let Ok(Some(bytes)) = redis.get_bytes(&key).await
        && let Ok(cached) = serde_json::from_slice::<CachedAdminSubjectState>(&bytes)
    {
        return Ok(Some(cached));
    }
    let Some(row) = crate::repositories::admin::get_admin_subject_state(pool, user_id).await?
    else {
        return Ok(None);
    };
    let state = CachedAdminSubjectState {
        role: row.role,
        is_active: row.is_active,
        locked_until_ts: row.locked_until.map(|dt| dt.timestamp()),
        force_password_reset: row.force_password_reset,
        password_changed_at_ts: row.password_changed_at.timestamp(),
        mfa_locked_until_ts: row.mfa_locked_until.map(|dt| dt.timestamp()),
        auth_epoch: row.auth_epoch,
        revoked_epoch: row.revoked_epoch,
    };
    if let Ok(encoded) = serde_json::to_vec(&state)
        && let Err(error) = redis
            .set_ex_bytes(&key, &encoded, SUBJECT_STATE_CACHE_TTL_SECS)
            .await
    {
        tracing::warn!(
            user_id = %user_id,
            error = %error,
            "Failed to populate admin subject state cache; serving from PostgreSQL"
        );
    }
    Ok(Some(state))
}

fn session_stale_response() -> Response {
    let message = "会话已失效或权限已变更，请重新登录";
    crate::audit::set_failure_reason("session_stale");
    crate::audit::mark_security_event();
    let mut response = (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({
            "success": false,
            "code": "SESSION_STALE",
            "error": "session_stale",
            "message": message,
        })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, "SESSION_STALE", message);
    response
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_auth_state_from_db(
    admin_db: Arc<PgPool>,
    redis: Arc<RedisClient>,
    password_policy_cache: Arc<crate::services::PasswordPolicyCache>,
) -> Result<AdminAuthState, String> {
    let manager = JwtKeyManager::new(admin_db.clone(), mazbri_core::ServiceName::Mgmt.as_str());
    match manager.get_jwt_secret().await {
        Ok(secret) => {
            info!("JWT 密钥已从数据库加载（HKDF 派生）");
            Ok(AdminAuthState {
                jwt_secret: secret,
                redis,
                admin_db: Some(admin_db),
                password_policy_cache: Some(password_policy_cache),
            })
        }
        Err(e) => Err(format!("Failed to load JWT secret from database: {e}")),
    }
}

/// Redis key for revoked admin JWT jti (logout denylist).
#[must_use]
pub fn revoked_jti_key(jti: &str) -> String {
    format!("admin:revoked_jti:{jti}")
}

/// Redis key for server-side session lock screen state keyed by `sid`.
#[must_use]
pub fn session_lock_key(sid: &str) -> String {
    format!("admin:session_lock:{sid}")
}

/// # Errors
///
/// Redis 访问失败时返回错误。
pub async fn is_session_locked(redis: &RedisClient, sid: &str) -> Result<bool, String> {
    let trimmed = sid.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    redis
        .exists(&session_lock_key(trimmed))
        .await
        .map_err(|e| format!("Failed to check session lock: {e}"))
}

/// # Errors
///
/// Redis 写入失败时返回错误。
pub async fn lock_session(redis: &RedisClient, sid: &str, ttl_secs: i64) -> Result<(), String> {
    let trimmed = sid.trim();
    if trimmed.is_empty() {
        return Err("Session id is empty".to_string());
    }
    let ttl = usize::saturating_from(ttl_secs.max(60));
    redis
        .set_ex_bytes(&session_lock_key(trimmed), b"1", ttl)
        .await
        .map_err(|e| format!("Failed to lock session: {e}"))
}

/// # Errors
///
/// Redis 删除失败时返回错误。
pub async fn unlock_session(redis: &RedisClient, sid: &str) -> Result<(), String> {
    let trimmed = sid.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    redis
        .del(&session_lock_key(trimmed))
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to unlock session: {e}"))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn revoke_jti(redis: &RedisClient, jti: &str, ttl_secs: i64) -> Result<(), String> {
    let ttl = usize::saturating_from(ttl_secs.max(1));
    redis
        .set_ex_bytes(&revoked_jti_key(jti), b"1", ttl)
        .await
        .map_err(|e| format!("Failed to revoke token: {e}"))
}
/// 无需请求头令牌的接口（完整路径精确匹配）。
///
/// 其中 MFA 相关接口凭请求体中的专用临时令牌调用，由处理器按类型严格校验。
/// `/auth/mfa/setup` 不在此列：它属于已登录用户的 MFA 设置，需要访问令牌。
pub const PUBLIC_ROUTES: [&str; 4] = [
    "/api/v1/mgmt/auth/login",
    "/api/v1/mgmt/auth/mfa/verify",
    "/api/v1/mgmt/auth/mfa/required-setup",
    "/api/v1/mgmt/auth/mfa/required-enable",
];
/// 只接受刷新令牌的接口。
pub const REFRESH_ROUTE: &str = "/api/v1/mgmt/auth/refresh";
/// 只接受强制改密临时令牌（`Authorization: Bearer`）的接口。
pub const PASSWORD_RESET_ROUTE: &str = "/api/v1/mgmt/auth/first-login-change-password";
/// 锁屏态下仍显式放行的接口（允许锁屏超时静默续期、查锁态、解锁与登出）。
pub const LOCK_EXEMPT_ROUTES: [&str; 4] = [
    "/api/v1/mgmt/auth/refresh",
    "/api/v1/mgmt/auth/unlock",
    "/api/v1/mgmt/auth/lock-status",
    "/api/v1/mgmt/auth/logout",
];

/// 判断当前匹配路由在会话锁屏态下是否豁免拦截。
#[must_use]
pub fn is_route_lock_exempt(matched_path: Option<&str>) -> bool {
    matched_path.is_some_and(|path| LOCK_EXEMPT_ROUTES.contains(&path))
}

/// 路由对令牌的要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    Public,
    Requires(TokenKind),
}

/// 按路由模板（`MatchedPath`，完整路径）精确判定所需令牌类型；
/// 未知/缺失路径一律要求访问令牌（默认拒绝其它类型）。
#[must_use]
pub fn route_auth(matched_path: Option<&str>) -> RouteAuth {
    match matched_path {
        Some(path) if PUBLIC_ROUTES.contains(&path) => RouteAuth::Public,
        Some(REFRESH_ROUTE) => RouteAuth::Requires(TokenKind::Refresh),
        Some(PASSWORD_RESET_ROUTE) => RouteAuth::Requires(TokenKind::PasswordReset),
        _ => RouteAuth::Requires(TokenKind::Access),
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let token = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// 认证凭证来源：区分显式 `Authorization: Bearer` 与浏览器 `HttpOnly` Cookie。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    Bearer,
    Cookie,
}

/// 跨站防护自定义请求头名（小写）。
pub const CSRF_HEADER_NAME: &str = "x-mazbri-requested-with";
/// 兼容标准 AJAX 请求头名（小写）。
pub const LEGACY_CSRF_HEADER_NAME: &str = "x-requested-with";

#[must_use]
pub fn has_valid_csrf_header(headers: &HeaderMap) -> bool {
    let has_non_empty = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    };
    has_non_empty(CSRF_HEADER_NAME) || has_non_empty(LEGACY_CSRF_HEADER_NAME)
}

fn is_state_changing_method(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    )
}

fn csrf_header_required_response() -> Response {
    let message = "缺少跨站防护请求头";
    crate::audit::set_failure_reason("csrf_header_required");
    crate::audit::mark_security_event();
    let mut response = (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "success": false,
            "code": "CSRF_HEADER_REQUIRED",
            "error": "csrf_header_required",
            "message": message,
        })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, "CSRF_HEADER_REQUIRED", message);
    response
}

fn session_locked_response() -> Response {
    let message = "会话已锁定，请解锁后继续";
    crate::audit::set_failure_reason("session_locked");
    let mut response = (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "success": false,
            "code": "SESSION_LOCKED",
            "error": "session_locked",
            "message": message,
        })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, "SESSION_LOCKED", message);
    response
}

fn request_token(headers: &HeaderMap, kind: TokenKind) -> Option<(String, AuthSource)> {
    match kind {
        TokenKind::Refresh => extract_bearer_or_session_cookie(headers, true),
        TokenKind::Access => extract_bearer_or_session_cookie(headers, false),
        // 临时令牌只通过 Bearer 头传递，不读取会话 Cookie。
        TokenKind::MfaPending | TokenKind::MfaSetup | TokenKind::PasswordReset => {
            bearer_token(headers).map(|token| (token, AuthSource::Bearer))
        }
    }
}

/// 校验令牌类型、签名、iss/aud/exp 与黑名单。
async fn authenticate(
    auth_state: &AdminAuthState,
    token: &str,
    kind: TokenKind,
) -> Result<AdminClaims, TokenRejection> {
    let claims = if kind == TokenKind::Refresh {
        admin_token::decode_refresh(token, &auth_state.jwt_secret)?
    } else {
        admin_token::decode_kind(token, &auth_state.jwt_secret, kind)?
    };
    // 签名已校验，身份可信：先记录操作人，后续拒绝也能归属到具体账号。
    audit_actor_from_claims(&claims);
    // 所有类型统一 fail-closed：黑名单查询失败时拒绝（503），不放行。
    admin_token::ensure_not_revoked(&auth_state.redis, &claims).await?;
    Ok(claims)
}

fn rejection_response(rejection: TokenRejection, token: &str, secret: &str) -> Response {
    admin_token::audit_rejection(rejection, token, secret);
    let status = if rejection == TokenRejection::CheckUnavailable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::UNAUTHORIZED
    };
    let mut response = (
        status,
        axum::Json(serde_json::json!({
            "error": rejection.reason(),
            "message": rejection.message(),
        })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, rejection.reason(), rejection.message());
    response
}

/// 管理端认证中间件：按完整路由模板正向放行。
///
/// - 公开接口（[`PUBLIC_ROUTES`]）直接放行；
/// - `/auth/refresh` 只接受刷新令牌；
/// - `/auth/first-login-change-password` 只接受 `password_reset` 临时令牌；
/// - 其余接口只接受 `access` 令牌，refresh、临时令牌、缺少类型的旧令牌一律 401。
pub async fn admin_auth_middleware(
    Extension(auth_state): Extension<Arc<AdminAuthState>>,
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let kind = match route_auth(matched) {
        RouteAuth::Public => return next.run(request).await,
        RouteAuth::Requires(kind) => kind,
    };
    let Some((token, auth_source)) = request_token(request.headers(), kind) else {
        crate::audit::set_failure_reason("missing_token");
        return unauthorized("missing_token", "缺少认证令牌");
    };
    if auth_source == AuthSource::Cookie
        && is_state_changing_method(request.method())
        && !has_valid_csrf_header(request.headers())
    {
        return csrf_header_required_response();
    }
    match authenticate(&auth_state, &token, kind).await {
        Ok(claims) => {
            if kind == TokenKind::Access
                && let Some(pool) = &auth_state.admin_db
            {
                let Some(uid) = uuid::Uuid::parse_str(&claims.user_id)
                    .ok()
                    .filter(|id| !id.is_nil())
                else {
                    return session_stale_response();
                };
                match load_or_fetch_subject_state(pool, &auth_state.redis, uid).await {
                    Ok(Some(subject_state)) => {
                        let now_ts = chrono::Utc::now().timestamp();
                        let policy = match &auth_state.password_policy_cache {
                            Some(cache) => Some(cache.get().await),
                            None => None,
                        };
                        if !evaluate_access_subject_state(
                            &subject_state,
                            &claims,
                            now_ts,
                            policy.as_ref(),
                        ) {
                            return session_stale_response();
                        }
                    }
                    Ok(None) => return session_stale_response(),
                    Err(error) => {
                        tracing::error!(
                            user_id = %uid,
                            error = %error,
                            "Failed to verify admin subject state from PostgreSQL"
                        );
                        return rejection_response(
                            TokenRejection::CheckUnavailable,
                            &token,
                            &auth_state.jwt_secret,
                        );
                    }
                }
            }
            if kind == TokenKind::Access
                && !is_route_lock_exempt(matched)
                && !claims.sid.trim().is_empty()
            {
                match is_session_locked(&auth_state.redis, &claims.sid).await {
                    Ok(true) => return session_locked_response(),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::error!(
                            sid = %claims.sid,
                            error = %error,
                            "Failed to verify session lock state from Redis"
                        );
                        return rejection_response(
                            TokenRejection::CheckUnavailable,
                            &token,
                            &auth_state.jwt_secret,
                        );
                    }
                }
            }
            request.extensions_mut().insert(claims);
            next.run(request).await
        }
        Err(rejection) => rejection_response(rejection, &token, &auth_state.jwt_secret),
    }
}

/// 把已验签令牌中的身份写入审计作用域（不记录令牌本身）。
fn audit_actor_from_claims(claims: &AdminClaims) {
    crate::audit::set_actor(
        uuid::Uuid::parse_str(&claims.user_id).ok(),
        Some(&claims.sub),
        Some(&claims.role),
    );
}

/// Prefer `Authorization: Bearer`, then session cookies (`mazbri_at` / `mazbri_rt`).
/// 空或非 `Bearer ` 头回退读取 Cookie 时仍标为 [`AuthSource::Cookie`]。
#[must_use]
pub fn extract_bearer_or_session_cookie(
    headers: &HeaderMap,
    prefer_refresh: bool,
) -> Option<(String, AuthSource)> {
    if let Some(auth_header) = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        && let Some(token) = auth_header.strip_prefix("Bearer ")
    {
        let token = token.trim();
        if !token.is_empty() {
            return Some((token.to_string(), AuthSource::Bearer));
        }
    }
    let name = if prefer_refresh {
        REFRESH_COOKIE
    } else {
        ACCESS_COOKIE
    };
    cookie_value(headers, name).map(|v| (v, AuthSource::Cookie))
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=')
            && k.trim() == name
        {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn cookie_secure_flag() -> bool {
    !mazbri_core::is_dev_flag()
}

fn format_set_cookie(name: &str, value: &str, max_age_secs: u64, clear: bool) -> String {
    let max_age = if clear { 0 } else { max_age_secs };
    let mut cookie = format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax");
    if cookie_secure_flag() {
        cookie.push_str("; Secure");
    }
    cookie
}

fn append_set_cookie(headers: &mut HeaderMap, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        headers.append(header::SET_COOKIE, value);
    }
}

/// 把已签发的 access / refresh 写进响应的 `Set-Cookie`。调用方自己决定 HTTP 状态。
pub fn set_session_cookies(
    response: &mut Response,
    access_token: &str,
    refresh_token: &str,
    access_max_age: u64,
    refresh_max_age: u64,
) {
    let headers = response.headers_mut();
    append_set_cookie(
        headers,
        &format_set_cookie(ACCESS_COOKIE, access_token, access_max_age, false),
    );
    append_set_cookie(
        headers,
        &format_set_cookie(REFRESH_COOKIE, refresh_token, refresh_max_age, false),
    );
}

/// Build JSON success response; if `token`/`refresh_token` present, set `HttpOnly` cookies
/// and **omit** those fields from the body (XSS cannot read them from JS storage).
pub fn json_with_session_cookies(
    mut data: serde_json::Value,
    refresh_max_age_secs: Option<u64>,
) -> Response {
    let access = data
        .get("token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_in = data
        .get("expires_in")
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(u64::saturating_from)))
        .unwrap_or(1800);
    let body_refresh_max_age = data
        .get("refresh_max_age")
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(u64::saturating_from)));

    if access.is_none() && refresh.is_none() {
        return crate::response::ApiResponse::ok(data).into_response();
    }

    let effective_refresh_max_age = body_refresh_max_age
        .or(refresh_max_age_secs)
        .or_else(|| refresh.as_ref().map(|_| DEFAULT_REFRESH_MAX_AGE_SECS));

    if let Some(obj) = data.as_object_mut() {
        obj.remove("token");
        obj.remove("refresh_token");
        obj.remove("refresh_max_age");
        if let Some(max_age) = effective_refresh_max_age
            && !obj.contains_key("refresh_expires_in")
        {
            obj.insert("refresh_expires_in".to_string(), serde_json::json!(max_age));
        }
        obj.insert("cookie_auth".to_string(), serde_json::json!(true));
    }

    let mut response = crate::response::ApiResponse::ok(data).into_response();
    let headers = response.headers_mut();
    if let Some(at) = access {
        append_set_cookie(
            headers,
            &format_set_cookie(ACCESS_COOKIE, &at, expires_in, false),
        );
    }
    if let Some(rt) = refresh {
        let max_age = effective_refresh_max_age.unwrap_or(DEFAULT_REFRESH_MAX_AGE_SECS);
        append_set_cookie(
            headers,
            &format_set_cookie(REFRESH_COOKIE, &rt, max_age, false),
        );
    }
    response
}

/// Expire session cookies (logout).
#[must_use]
pub fn clear_session_cookies(mut response: Response) -> Response {
    let headers = response.headers_mut();
    append_set_cookie(headers, &format_set_cookie(ACCESS_COOKIE, "", 0, true));
    append_set_cookie(headers, &format_set_cookie(REFRESH_COOKIE, "", 0, true));
    response
}
pub fn get_claims(request: &Request) -> Option<&AdminClaims> {
    request.extensions().get::<AdminClaims>()
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn require_role(claims: &AdminClaims, required_roles: &[&str]) -> Result<(), Box<Response>> {
    if required_roles.contains(&claims.role.as_str()) {
        Ok(())
    } else {
        Err(Box::new(forbidden(
            "insufficient_permissions",
            &format!("此操作需要以下角色之一: {}", required_roles.join(", ")),
        )))
    }
}
/// 超级管理员角色代码（显示名“超级管理员”，全系统唯一，不可新建）。
pub const ROLE_SUPER_ADMIN: &str = "R_ADMIN";
/// 管理员角色代码（显示名“管理员”，拥有全部业务权限；代码沿用历史值 `R_FINANCE`）。
pub const ROLE_ADMIN: &str = "R_FINANCE";
/// 只读用户角色代码。
pub const ROLE_VIEWER: &str = "R_VIEWER";

#[must_use]
pub fn can_manage_certificates(claims: &AdminClaims) -> bool {
    is_admin(claims)
}
#[must_use]
pub fn can_manage_tenants(claims: &AdminClaims) -> bool {
    is_business_admin(claims)
}
#[must_use]
pub fn can_access_settings(claims: &AdminClaims) -> bool {
    is_admin(claims)
}
#[must_use]
pub fn can_manage_admins(claims: &AdminClaims) -> bool {
    is_admin(claims)
}
/// 是否为超级管理员（`R_ADMIN`）。
#[must_use]
pub fn is_admin(claims: &AdminClaims) -> bool {
    claims.role == ROLE_SUPER_ADMIN
}
/// 是否拥有业务读写权限：超级管理员或管理员（`R_ADMIN` / `R_FINANCE`）。
#[must_use]
pub fn is_business_admin(claims: &AdminClaims) -> bool {
    matches!(claims.role.as_str(), ROLE_SUPER_ADMIN | ROLE_ADMIN)
}
#[must_use]
pub fn can_write_business(claims: &AdminClaims) -> bool {
    is_business_admin(claims)
}
#[must_use]
pub fn can_access_control_panel(claims: &AdminClaims) -> bool {
    is_admin(claims)
}
#[must_use]
pub fn can_assign_role(claims: &AdminClaims, target_role: &str) -> bool {
    get_role_level(&claims.role) >= get_role_level(target_role)
}
#[must_use]
pub fn get_role_level(role: &str) -> u8 {
    match role {
        ROLE_SUPER_ADMIN => 3,
        ROLE_ADMIN => 2,
        ROLE_VIEWER => 1,
        _ => 0,
    }
}
#[must_use]
pub fn is_read_only(claims: &AdminClaims) -> bool {
    claims.role == ROLE_VIEWER
}
/// 上游免代码工作台写权限：业务读写角色（`R_ADMIN` / `R_FINANCE`），与上游供给/通道/路由写权一致。
///
/// 观察者（`R_VIEWER`）对工作台与草稿箱统一只读。
#[must_use]
pub fn can_write_upstream_connector(claims: &AdminClaims) -> bool {
    is_business_admin(claims)
}
fn unauthorized(error: &str, message: &str) -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error" : error, "message" : message })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, error, message);
    response
}
fn forbidden(error: &str, message: &str) -> Response {
    let mut response = (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({ "error" : error, "message" : message })),
    )
        .into_response();
    AuditErrorInfo::attach(&mut response, error, message);
    response
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn extract_user_id(claims: &AdminClaims) -> Result<uuid::Uuid, crate::error::ApiError> {
    let uid = uuid::Uuid::parse_str(&claims.user_id).map_err(|e| {
        tracing::warn!(
            action = "extract_user_id", user_id_raw = % claims.user_id, error = % e,
            "Invalid user_id in JWT claims / JWT claims 中的 user_id 无效"
        );
        crate::error::ApiError::Unauthorized
    })?;
    if uid.is_nil() {
        tracing::warn!(
            action = "extract_user_id", user_id_raw = % claims.user_id,
            "Nil UUID in JWT claims / JWT claims 中的 user_id 为空 UUID"
        );
        return Err(crate::error::ApiError::Unauthorized);
    }
    Ok(uid)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn extract_user_id_response(
    claims: &AdminClaims,
) -> Result<uuid::Uuid, (StatusCode, axum::Json<serde_json::Value>)> {
    let uid = uuid::Uuid::parse_str(&claims.user_id).map_err(|e| {
        tracing::warn!(
            action = "extract_user_id", user_id_raw = % claims.user_id, error = % e,
            "Invalid user_id in JWT claims / JWT claims 中的 user_id 无效"
        );
        (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!(
                { "error" : "invalid_token", "message" :
                "令牌中的用户标识无效", "messageKey" :
                "api.auth.invalid_user_id" }
            )),
        )
    })?;
    if uid.is_nil() {
        tracing::warn!(
            action = "extract_user_id", user_id_raw = % claims.user_id,
            "Nil UUID in JWT claims / JWT claims 中的 user_id 为空 UUID"
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!(
                { "error" : "invalid_token", "message" :
                "令牌中的用户标识无效", "messageKey" :
                "api.auth.invalid_user_id" }
            )),
        ));
    }
    Ok(uid)
}

#[cfg(test)]
mod route_auth_tests {
    use super::*;
    use crate::audit::route_map::{API_PREFIX, ROUTES};

    #[test]
    fn public_routes_are_exact_full_paths() {
        for path in PUBLIC_ROUTES {
            assert_eq!(route_auth(Some(path)), RouteAuth::Public);
        }
        // 不再接受后缀匹配或相对路径。
        for path in [
            "/auth/login",
            "/api/v1/mgmt/admin-users/auth/login",
            "/api/v1/mgmt/hypothetical/{a}/{b}",
            "/api/v1/mgmt/auth/login/",
            "/api/v1/mgmt//auth/login",
            "/other/api/v1/mgmt/auth/login",
            "/api/v1/mgmt/auth/mfa/verify/extra",
        ] {
            assert_eq!(
                route_auth(Some(path)),
                RouteAuth::Requires(TokenKind::Access),
                "{path}"
            );
        }
    }

    #[test]
    fn mfa_setup_requires_access_token() {
        assert_eq!(
            route_auth(Some("/api/v1/mgmt/auth/mfa/setup")),
            RouteAuth::Requires(TokenKind::Access)
        );
    }

    #[test]
    fn special_routes_require_their_own_token_type() {
        assert_eq!(
            route_auth(Some(REFRESH_ROUTE)),
            RouteAuth::Requires(TokenKind::Refresh)
        );
        assert_eq!(
            route_auth(Some(PASSWORD_RESET_ROUTE)),
            RouteAuth::Requires(TokenKind::PasswordReset)
        );
    }

    #[test]
    fn missing_matched_path_defaults_to_access() {
        assert_eq!(route_auth(None), RouteAuth::Requires(TokenKind::Access));
    }

    #[test]
    fn every_known_route_except_auth_entrypoints_requires_access() {
        let special = [
            "/auth/login",
            "/auth/mfa/verify",
            "/auth/mfa/required-setup",
            "/auth/mfa/required-enable",
            "/auth/refresh",
            "/auth/first-login-change-password",
        ];
        for route in ROUTES {
            let full = format!("{API_PREFIX}{}", route.path);
            if special.contains(&route.path) {
                assert_ne!(
                    route_auth(Some(&full)),
                    RouteAuth::Requires(TokenKind::Access),
                    "{full}"
                );
            } else {
                assert_eq!(
                    route_auth(Some(&full)),
                    RouteAuth::Requires(TokenKind::Access),
                    "{full}"
                );
            }
        }
    }

    #[test]
    fn temp_tokens_are_only_read_from_bearer_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("mazbri_at=cookie-value"),
        );
        assert_eq!(request_token(&headers, TokenKind::PasswordReset), None);
        assert_eq!(
            request_token(&headers, TokenKind::Access),
            Some(("cookie-value".to_string(), AuthSource::Cookie))
        );
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer header-value"),
        );
        assert_eq!(
            request_token(&headers, TokenKind::PasswordReset),
            Some(("header-value".to_string(), AuthSource::Bearer))
        );
    }
}

#[cfg(test)]
mod role_helper_tests {
    use super::*;

    fn claims(role: &str) -> AdminClaims {
        AdminClaims {
            iss: "mazbri-mgmt".to_string(),
            aud: None,
            sub: "tester".to_string(),
            user_id: uuid::Uuid::nil().to_string(),
            role: role.to_string(),
            iat: 0,
            exp: 0,
            jti: None,
            token_type: None,
            sid: uuid::Uuid::nil().to_string(),
            sxp: None,
            auth_epoch: 0,
            revoked_epoch: 0,
        }
    }

    #[test]
    fn evaluate_access_subject_state_checks_epoch_role_lock_expiry_and_super_admin_immunity() {
        let c = claims(ROLE_ADMIN);
        let now_ts = chrono::Utc::now().timestamp();
        let base = CachedAdminSubjectState {
            role: ROLE_ADMIN.to_string(),
            is_active: true,
            locked_until_ts: None,
            force_password_reset: false,
            password_changed_at_ts: now_ts - 3600,
            mfa_locked_until_ts: None,
            auth_epoch: 0,
            revoked_epoch: 0,
        };
        let policy = crate::services::PasswordPolicy::default();
        assert!(evaluate_access_subject_state(
            &base,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut wrong_epoch = base.clone();
        wrong_epoch.auth_epoch = 1;
        assert!(!evaluate_access_subject_state(
            &wrong_epoch,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut wrong_revoked = base.clone();
        wrong_revoked.revoked_epoch = 1;
        assert!(!evaluate_access_subject_state(
            &wrong_revoked,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut mfa_locked = base.clone();
        mfa_locked.mfa_locked_until_ts = Some(now_ts + 60);
        assert!(!evaluate_access_subject_state(
            &mfa_locked,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut expired_pwd = base.clone();
        expired_pwd.password_changed_at_ts = now_ts - 400 * 86_400;
        assert!(!evaluate_access_subject_state(
            &expired_pwd,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut wrong_role = base.clone();
        wrong_role.role = ROLE_VIEWER.to_string();
        assert!(!evaluate_access_subject_state(
            &wrong_role,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut disabled = base.clone();
        disabled.is_active = false;
        assert!(!evaluate_access_subject_state(
            &disabled,
            &c,
            now_ts,
            Some(&policy)
        ));

        let mut locked = base.clone();
        locked.locked_until_ts = Some(now_ts + 50);
        assert!(!evaluate_access_subject_state(
            &locked,
            &c,
            now_ts,
            Some(&policy)
        ));
        assert!(evaluate_access_subject_state(
            &locked,
            &c,
            now_ts + 50,
            Some(&policy)
        ));

        let super_claims = claims(ROLE_SUPER_ADMIN);
        let super_state = CachedAdminSubjectState {
            role: ROLE_SUPER_ADMIN.to_string(),
            is_active: true,
            locked_until_ts: Some(now_ts + 999),
            force_password_reset: false,
            password_changed_at_ts: now_ts - 3600,
            mfa_locked_until_ts: None,
            auth_epoch: 0,
            revoked_epoch: 0,
        };
        assert!(evaluate_access_subject_state(
            &super_state,
            &super_claims,
            now_ts,
            Some(&policy)
        ));
    }

    #[test]
    fn super_admin_only_helpers() {
        assert!(is_admin(&claims(ROLE_SUPER_ADMIN)));
        for role in [ROLE_ADMIN, ROLE_VIEWER, "R_OPERATOR", ""] {
            let c = claims(role);
            assert!(!is_admin(&c), "{role}");
            assert!(!can_manage_admins(&c), "{role}");
            assert!(!can_manage_certificates(&c), "{role}");
            assert!(!can_access_settings(&c), "{role}");
            assert!(!can_access_control_panel(&c), "{role}");
        }
    }

    #[test]
    fn business_helpers_cover_super_admin_and_admin_only() {
        for role in [ROLE_SUPER_ADMIN, ROLE_ADMIN] {
            let c = claims(role);
            assert!(is_business_admin(&c), "{role}");
            assert!(can_manage_tenants(&c), "{role}");
            assert!(can_write_business(&c), "{role}");
        }
        // 历史角色 R_OPERATOR 已移除，不再拥有任何业务权限。
        for role in [ROLE_VIEWER, "R_OPERATOR", ""] {
            let c = claims(role);
            assert!(!is_business_admin(&c), "{role}");
            assert!(!can_manage_tenants(&c), "{role}");
            assert!(!can_write_business(&c), "{role}");
        }
        assert!(is_read_only(&claims(ROLE_VIEWER)));
        assert!(!is_read_only(&claims(ROLE_ADMIN)));
        assert!(!is_read_only(&claims(ROLE_SUPER_ADMIN)));
    }

    #[test]
    fn upstream_connector_write_allows_biz_and_denies_viewer() {
        assert!(can_write_upstream_connector(&claims(ROLE_SUPER_ADMIN)));
        assert!(can_write_upstream_connector(&claims(ROLE_ADMIN)));
        for role in [ROLE_VIEWER, "R_OPERATOR", ""] {
            assert!(
                !can_write_upstream_connector(&claims(role)),
                "{role} must not write upstream connector workbench"
            );
        }
    }

    #[test]
    fn role_levels_ignore_legacy_operator() {
        assert_eq!(get_role_level(ROLE_SUPER_ADMIN), 3);
        assert_eq!(get_role_level(ROLE_ADMIN), 2);
        assert_eq!(get_role_level(ROLE_VIEWER), 1);
        assert_eq!(get_role_level("R_OPERATOR"), 0);
        assert!(can_assign_role(&claims(ROLE_SUPER_ADMIN), ROLE_ADMIN));
        assert!(!can_assign_role(&claims(ROLE_ADMIN), ROLE_SUPER_ADMIN));
        assert!(!can_assign_role(&claims(ROLE_VIEWER), ROLE_ADMIN));
    }

    #[test]
    fn cookie_auth_source_and_csrf_header_guard() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("{ACCESS_COOKIE}=tok-cookie")
                .parse()
                .expect("cookie"),
        );
        // 非 Bearer Authorization 头回退读取 Cookie 时仍标为 AuthSource::Cookie。
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Basic Zm9vOmJhcg==".parse().expect("auth"),
        );
        let extracted = extract_bearer_or_session_cookie(&headers, false);
        assert_eq!(
            extracted,
            Some(("tok-cookie".to_string(), AuthSource::Cookie))
        );
        assert!(!has_valid_csrf_header(&headers));
        assert!(is_state_changing_method(&axum::http::Method::POST));
        assert!(is_state_changing_method(&axum::http::Method::DELETE));
        assert!(!is_state_changing_method(&axum::http::Method::GET));

        headers.insert(
            "x-mazbri-requested-with",
            "XMLHttpRequest".parse().expect("csrf"),
        );
        assert!(has_valid_csrf_header(&headers));

        let mut bearer_headers = axum::http::HeaderMap::new();
        bearer_headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer tok-bearer".parse().expect("bearer"),
        );
        assert_eq!(
            extract_bearer_or_session_cookie(&bearer_headers, false),
            Some(("tok-bearer".to_string(), AuthSource::Bearer))
        );
    }

    #[test]
    fn session_lock_exempt_routes_and_key_format() {
        assert_eq!(session_lock_key("sid-123"), "admin:session_lock:sid-123");
        for path in LOCK_EXEMPT_ROUTES {
            assert!(is_route_lock_exempt(Some(path)), "{path} must be exempt");
        }
        for path in [
            "/api/v1/mgmt/auth/me",
            "/api/v1/mgmt/auth/lock",
            "/api/v1/mgmt/tenants",
            "/api/v1/mgmt/billing/bills",
        ] {
            assert!(
                !is_route_lock_exempt(Some(path)),
                "{path} must be blocked when session locked"
            );
        }
        assert!(!is_route_lock_exempt(None));
    }
}
