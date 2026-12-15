use mazbri_auth::{
    AuthError, AuthService as AuthServiceInner, KeyValidationRecorder, TenantAccessError,
    TenantStatusAndWhitelistCache,
};
use mazbri_rpc::RpcError;
use mazbri_rpc::auth::{
    AuthService, HealthResponse, ValidateApiKeyRequest, ValidateApiKeyResponse,
};
use sqlx::PgPool;
use sqlx::types::chrono::Utc;
use std::net::IpAddr;
use std::sync::Arc;
use tarpc::context::Context;
use uuid::Uuid;

fn auth_error_to_rpc(err: &AuthError) -> RpcError {
    match err {
        AuthError::Core(core_err) => RpcError::from(core_err),
        AuthError::InvalidApiKeyFormat(_)
        | AuthError::ApiKeyNotFound(_)
        | AuthError::ApiKeyExpired(_)
        | AuthError::ApiKeyDisabled(_)
        | AuthError::InvalidJwtToken(_)
        | AuthError::JwtTokenExpired(_) => RpcError::Unauthorized {
            message: "认证失败".into(),
        },
        AuthError::IpNotWhitelisted(_) | AuthError::TenantSuspended(_) => RpcError::Forbidden {
            message: "权限不足".into(),
        },
        AuthError::TenantNotFound(id) => RpcError::NotFound {
            resource: "tenant".into(),
            id: id.clone(),
        },
    }
}

fn db_error_to_rpc(msg: &str) -> RpcError {
    tracing::warn!(error = msg, "数据库查询错误");
    RpcError::DatabaseError {
        message: "数据库错误".into(),
    }
}

#[derive(Clone)]
pub struct AuthTarpcService {
    auth_service: Arc<AuthServiceInner>,
}

impl AuthTarpcService {
    pub fn new(db: Arc<PgPool>, config: mazbri_auth::AuthServiceConfig) -> Self {
        Self::with_whitelist_db(db.clone(), db, config)
    }

    pub fn with_whitelist_db(
        db: Arc<PgPool>,
        platform_db: Arc<PgPool>,
        config: mazbri_auth::AuthServiceConfig,
    ) -> Self {
        let auth_service = Arc::new(AuthServiceInner::with_whitelist_db(db, platform_db, config));
        Self { auth_service }
    }

    pub fn tenant_security(&self) -> TenantStatusAndWhitelistCache {
        self.auth_service.tenant_security().clone()
    }

    pub fn api_key_validator(&self) -> Arc<mazbri_auth::ApiKeyValidator> {
        Arc::clone(self.auth_service.api_key_validator())
    }

    async fn enforce_tenant_and_ip(
        &self,
        tenant_uuid: Uuid,
        client_ip: Option<IpAddr>,
    ) -> Result<(), RpcError> {
        let tenant_id_str = tenant_uuid.to_string();
        let snapshot = match self
            .auth_service
            .tenant_security()
            .get_snapshot(tenant_uuid)
            .await
        {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) | Err(TenantAccessError::NotFound) => {
                return Err(RpcError::NotFound {
                    resource: "tenant".into(),
                    id: tenant_id_str,
                });
            }
            Err(TenantAccessError::Internal(msg)) => {
                return Err(db_error_to_rpc(&msg));
            }
            Err(TenantAccessError::Suspended) => {
                let err = AuthError::TenantSuspended(tenant_id_str);
                if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&err) {
                    mazbri_auth::record_auth_failure(reason);
                }
                return Err(auth_error_to_rpc(&err));
            }
            Err(TenantAccessError::IpForbidden(ip_reason)) => {
                let err = AuthError::IpNotWhitelisted(ip_reason);
                if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&err) {
                    mazbri_auth::record_auth_failure(reason);
                }
                return Err(auth_error_to_rpc(&err));
            }
        };
        if !snapshot.enabled {
            let err = AuthError::TenantSuspended(tenant_id_str);
            if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&err) {
                mazbri_auth::record_auth_failure(reason);
            }
            return Err(auth_error_to_rpc(&err));
        }
        if self.auth_service.config().enable_ip_whitelist
            && let Err(err) = snapshot.evaluate_ip(client_ip)
        {
            return Err(match err {
                TenantAccessError::IpForbidden(ip_reason) => {
                    let auth_err = AuthError::IpNotWhitelisted(ip_reason);
                    if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&auth_err)
                    {
                        mazbri_auth::record_auth_failure(reason);
                    }
                    auth_error_to_rpc(&auth_err)
                }
                TenantAccessError::Internal(msg) => RpcError::Internal { message: msg },
                TenantAccessError::NotFound => RpcError::NotFound {
                    resource: "tenant".into(),
                    id: tenant_id_str,
                },
                TenantAccessError::Suspended => {
                    let auth_err = AuthError::TenantSuspended(tenant_id_str);
                    if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&auth_err)
                    {
                        mazbri_auth::record_auth_failure(reason);
                    }
                    auth_error_to_rpc(&auth_err)
                }
            });
        }
        Ok(())
    }
}

impl AuthService for AuthTarpcService {
    async fn validate_api_key(
        self,
        _context: Context,
        req: ValidateApiKeyRequest,
    ) -> ValidateApiKeyResponse {
        let recorder = KeyValidationRecorder::new("api_key");
        let _timer = recorder.start_timer();
        let started_at = std::time::Instant::now();
        tracing::debug!(
            api_key_prefix = %req.api_key.split('_').nth(1).unwrap_or("invalid"),
            "Auth tarpc validate_api_key request received"
        );
        match self
            .auth_service
            .api_key_validator()
            .validate(&req.api_key)
            .await
        {
            Ok(key_auth) => {
                if let Err(rpc_err) = self
                    .enforce_tenant_and_ip(key_auth.tenant_id, req.client_ip)
                    .await
                {
                    tracing::warn!(
                        tenant_id = %key_auth.tenant_id,
                        error = %rpc_err.message(),
                        elapsed_ms = started_at.elapsed().as_millis(),
                        "Auth tarpc validate_api_key rejected by tenant status or IP whitelist"
                    );
                    return ValidateApiKeyResponse {
                        valid: false,
                        tenant_id: String::new(),
                        api_key_prefix: String::new(),
                        api_key_id: String::new(),
                        scopes: Vec::new(),
                        error: Some(rpc_err),
                    };
                }
                tracing::debug!(
                    tenant_id = %key_auth.tenant_id,
                    api_key_prefix = %key_auth.api_key_prefix,
                    elapsed_ms = started_at.elapsed().as_millis(),
                    "Auth tarpc validate_api_key request succeeded"
                );
                recorder.record_valid();
                ValidateApiKeyResponse {
                    valid: true,
                    tenant_id: key_auth.tenant_id.to_string(),
                    api_key_prefix: key_auth.api_key_prefix,
                    api_key_id: key_auth.credential_id.to_string(),
                    scopes: key_auth.scopes,
                    error: None,
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    elapsed_ms = started_at.elapsed().as_millis(),
                    "Auth tarpc validate_api_key request failed"
                );
                match e {
                    AuthError::ApiKeyNotFound(_) => recorder.record_not_found(),
                    AuthError::ApiKeyExpired(_) => recorder.record_expired(),
                    AuthError::ApiKeyDisabled(_) => recorder.record_disabled(),
                    _ => recorder.record_invalid_format(),
                }
                if let Some(reason) = mazbri_auth::AuthFailureReason::from_auth_error(&e) {
                    mazbri_auth::record_auth_failure(reason);
                }
                let rpc_err = auth_error_to_rpc(&e);
                ValidateApiKeyResponse {
                    valid: false,
                    tenant_id: String::new(),
                    api_key_prefix: String::new(),
                    api_key_id: String::new(),
                    scopes: Vec::new(),
                    error: Some(rpc_err),
                }
            }
        }
    }

    fn health(self, _context: Context) -> impl std::future::Future<Output = HealthResponse> {
        std::future::ready(HealthResponse {
            status: "ok".to_string(),
            service: "auth-service".to_string(),
            timestamp: Utc::now().timestamp(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_auth::TenantSecuritySnapshot;
    use std::time::Duration;

    fn test_service_with_whitelist(enable_ip_whitelist: bool) -> AuthTarpcService {
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        let cfg = mazbri_auth::AuthServiceConfig {
            enable_ip_whitelist,
            ..mazbri_auth::AuthServiceConfig::default()
        };
        AuthTarpcService::new(Arc::new(db), cfg)
    }

    fn test_service() -> AuthTarpcService {
        test_service_with_whitelist(false)
    }

    #[test]
    fn auth_error_to_rpc_folds_credentials_and_preserves_backpressure() {
        assert!(matches!(
            auth_error_to_rpc(&AuthError::ApiKeyNotFound("p1".into())),
            RpcError::Unauthorized { .. }
        ));
        assert!(matches!(
            auth_error_to_rpc(&AuthError::ApiKeyDisabled("p1".into())),
            RpcError::Unauthorized { .. }
        ));
        assert!(matches!(
            auth_error_to_rpc(&AuthError::ApiKeyExpired("p1".into())),
            RpcError::Unauthorized { .. }
        ));
        assert!(matches!(
            auth_error_to_rpc(&AuthError::TenantSuspended("t1".into())),
            RpcError::Forbidden { .. }
        ));
        assert!(matches!(
            auth_error_to_rpc(&AuthError::IpNotWhitelisted("1.2.3.4".into())),
            RpcError::Forbidden { .. }
        ));
        assert!(matches!(
            auth_error_to_rpc(&AuthError::Core(
                mazbri_core::CoreError::service_unavailable("auth-argon2-verifier")
            )),
            RpcError::ServiceUnavailable { .. }
        ));
    }

    #[tokio::test]
    async fn tenant_cache_hit_and_invalidation_and_validate_api_key() {
        let svc = test_service();
        let tenant_uuid = Uuid::new_v4();
        let tenant_id = tenant_uuid.to_string();
        // Even with whitelist rules configured, enable_ip_whitelist=false skips IP check when client_ip=None.
        svc.tenant_security().cache_snapshot(
            tenant_uuid,
            TenantSecuritySnapshot::new(
                "ACME".into(),
                "Acme".into(),
                true,
                Some(3600),
                &["203.0.113.0/24".into()],
            ),
        );

        let cached_snap = svc
            .tenant_security()
            .peek_valid_snapshot(tenant_uuid)
            .expect("cached tenant snapshot");
        assert_eq!(cached_snap.name, "Acme");

        // Cached API key + cached enabled tenant succeeds without hitting DB.
        let api_key = "mazbri_live01_secretval";
        svc.api_key_validator().cache_validation(
            api_key,
            mazbri_auth::ApiKeyAuth {
                credential_id: Uuid::new_v4(),
                tenant_id: tenant_uuid,
                api_key_prefix: "live01".into(),
                scopes: vec!["api:read".into()],
            },
            Duration::from_secs(60),
        );
        let ok = svc
            .clone()
            .validate_api_key(
                tarpc::context::current(),
                ValidateApiKeyRequest {
                    api_key: api_key.into(),
                    client_ip: None,
                },
            )
            .await;
        assert!(ok.valid);
        assert_eq!(ok.tenant_id, tenant_id);

        // Tenant security cache invalidation clears cached snapshot immediately.
        svc.tenant_security().invalidate_all();
        assert!(
            svc.tenant_security()
                .peek_valid_snapshot(tenant_uuid)
                .is_none()
        );

        let health = svc.clone().health(tarpc::context::current()).await;
        assert_eq!(health.status, "ok");
        assert_eq!(health.service, "auth-service");
        svc.api_key_validator().shutdown().await;
    }

    #[tokio::test]
    async fn enforce_tenant_and_ip_maps_suspended_ip_denied_and_malformed_cidr() {
        let svc = test_service_with_whitelist(true);

        // Suspended tenant -> Forbidden
        let suspended_id = Uuid::new_v4();
        svc.tenant_security().cache_snapshot(
            suspended_id,
            TenantSecuritySnapshot::new("SUSP".into(), "Suspended".into(), false, None, &[]),
        );
        assert!(matches!(
            svc.enforce_tenant_and_ip(suspended_id, None).await,
            Err(RpcError::Forbidden { .. })
        ));

        // Active tenant with whitelist -> allowed IP passes, denied/missing IP -> Forbidden
        let wl_id = Uuid::new_v4();
        svc.tenant_security().cache_snapshot(
            wl_id,
            TenantSecuritySnapshot::new(
                "WL".into(),
                "Whitelisted".into(),
                true,
                None,
                &["10.20.0.0/16".into()],
            ),
        );
        let allowed_ip: IpAddr = "10.20.1.5".parse().expect("ip");
        let denied_ip: IpAddr = "198.51.100.1".parse().expect("ip");
        assert!(
            svc.enforce_tenant_and_ip(wl_id, Some(allowed_ip))
                .await
                .is_ok()
        );
        assert!(matches!(
            svc.enforce_tenant_and_ip(wl_id, Some(denied_ip)).await,
            Err(RpcError::Forbidden { .. })
        ));
        assert!(matches!(
            svc.enforce_tenant_and_ip(wl_id, None).await,
            Err(RpcError::Forbidden { .. })
        ));

        // Malformed CIDR -> RpcError::Internal
        let bad_cidr_id = Uuid::new_v4();
        svc.tenant_security().cache_snapshot(
            bad_cidr_id,
            TenantSecuritySnapshot::new(
                "BAD".into(),
                "BadCidr".into(),
                true,
                None,
                &["invalid-cidr".into()],
            ),
        );
        assert!(matches!(
            svc.enforce_tenant_and_ip(bad_cidr_id, Some(allowed_ip))
                .await,
            Err(RpcError::Internal { .. })
        ));

        svc.api_key_validator().shutdown().await;
    }
}
