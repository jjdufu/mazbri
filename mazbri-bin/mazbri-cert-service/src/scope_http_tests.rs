use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use mazbri_core::derive_service_token;
use parking_lot::Mutex as ParkingMutex;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use crate::audit::{ActorMode, CertAudit, CertAuditConfig};
use crate::auth::AuthState;
use crate::base_authorization_service::BaseAuthorizationState;
use crate::config_center::ConfigRepository;
use crate::db::{CertificateRepository, RevocationCache};
use crate::node_registry::NodeRegistryRepository;
use crate::san::{EnvSource, SanConfig, SanMode, SanPolicy};
use crate::server::{AppState, create_app};
use crate::token::{ScopeMode, TokenTable};

const MASTER: &str = "example-master";
const PREVIOUS: &str = "previous-master";

fn token(caller: &str) -> String {
    derive_service_token(MASTER, caller)
}

fn build_app(scope_mode: ScopeMode, actor_mode: ActorMode) -> axum::Router {
    let tokens = Arc::new(TokenTable::from_masters(MASTER, Some(PREVIOUS)).expect("tokens"));
    let pool = Arc::new(
        PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .expect("lazy pool"),
    );
    let repo = Arc::new(CertificateRepository::new(Arc::clone(&pool)));
    let audit_config = CertAuditConfig {
        actor_mode,
        ..CertAuditConfig::default()
    };
    let (audit, _) = CertAudit::start(
        &audit_config,
        std::env::temp_dir().as_path(),
        None,
        Arc::clone(&tokens),
    )
    .expect("audit");
    let san = SanPolicy::from_config(
        &SanConfig {
            mode: SanMode::Compose,
            cluster_domain: None,
            binary_suffix: None,
            extra_sans: Vec::new(),
        },
        &EnvSource,
    )
    .expect("san");
    create_app(AppState {
        base_authorization: Arc::new(BaseAuthorizationState::new(repo.clone())),
        auth_state: Arc::new(AuthState::new(tokens, scope_mode)),
        repo,
        revocation_cache: Arc::new(RevocationCache::new()),
        node_repo: Arc::new(NodeRegistryRepository::new(Arc::clone(&pool))),
        config_repo: Arc::new(ConfigRepository::new(pool)),
        san_policy: Arc::new(san),
        root_material_cache: Arc::new(ParkingMutex::new(None)),
        root_material_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        audit,
    })
}

fn request(method: &str, uri: &str, bearer: Option<&str>, body: &'static [u8]) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if !body.is_empty() {
        builder = builder.header("content-type", "application/json");
    }
    let mut request = builder.body(Body::from(body)).expect("request");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
    request
}

async fn call(app: &axum::Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65_536)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn denied(status: StatusCode, body: &str) -> bool {
    status == StatusCode::FORBIDDEN && body.contains("insufficient_scope")
}

#[tokio::test]
async fn identifies_master_derived_and_previous_tokens() {
    let app = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    let (status, body) = call(&app, request("GET", "/health", None, b"")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&app, request("GET", "/configs/mazbri-gateway", None, b"")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("missing_token"), "{body}");
    let (status, body) = call(
        &app,
        request("GET", "/configs/mazbri-gateway", Some("not-a-token"), b""),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("invalid_token"), "{body}");
    let mut raw = request("GET", "/configs/mazbri-gateway", None, b"");
    raw.headers_mut()
        .insert("authorization", "Token nope".parse().expect("header"));
    let (status, _) = call(&app, raw).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = call(&app, request("GET", "/ca", Some(MASTER), b"")).await;
    assert!(
        !denied(status, &body),
        "admin should pass scope: {status} {body}"
    );
    let (status, body) = call(&app, request("GET", "/ca", Some(PREVIOUS), b"")).await;
    assert!(
        !denied(status, &body),
        "previous admin should pass scope: {status} {body}"
    );
    let previous_gateway = derive_service_token(PREVIOUS, "mazbri-gateway");
    let (status, body) = call(
        &app,
        request(
            "GET",
            "/configs/mazbri-gateway",
            Some(&previous_gateway),
            b"",
        ),
    )
    .await;
    assert!(
        !denied(status, &body),
        "previous derived token: {status} {body}"
    );
}

async fn assert_enforce_cases(app: &axum::Router, cases: &[(&str, &str, &str, bool)]) {
    for &(method, uri, bearer, expect_deny) in cases {
        let (status, body) = call(app, request(method, uri, Some(bearer), b"")).await;
        assert_eq!(
            denied(status, &body),
            expect_deny,
            "{method} {uri} caller-token-prefix {} => {status} {body}",
            &bearer[..8.min(bearer.len())]
        );
    }
}

#[tokio::test]
async fn enforce_matrix_and_matched_path_distinguishes_search() {
    let app = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    let gateway = token("mazbri-gateway");
    let bypass = token("mazbri-bypass");
    let auth = token("mazbri-auth");
    let wait = token("mazbri-wait-deps");
    let cases = [
        ("GET", "/configs/mazbri-gateway", gateway.as_str(), false),
        ("GET", "/configs/mazbri-auth", auth.as_str(), false),
        ("GET", "/configs/mazbri-gateway", auth.as_str(), true),
        ("GET", "/configs/search", gateway.as_str(), true),
        ("GET", "/configs/mazbri-gateway", wait.as_str(), true),
        (
            "GET",
            "/certificates/by-subject/mazbri-gateway",
            gateway.as_str(),
            false,
        ),
        (
            "GET",
            "/certificates/by-subject/%20mazbri-gateway%20",
            gateway.as_str(),
            false,
        ),
        (
            "GET",
            "/certificates/by-subject/mazbri-auth",
            gateway.as_str(),
            true,
        ),
        ("GET", "/nodes", gateway.as_str(), false),
        ("GET", "/nodes", wait.as_str(), false),
        ("GET", "/nodes", auth.as_str(), true),
        (
            "GET",
            "/authorizations/root/current/materials",
            gateway.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/current/materials",
            bypass.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/current/materials",
            auth.as_str(),
            true,
        ),
        (
            "GET",
            "/authorizations/root/current/materials",
            wait.as_str(),
            true,
        ),
        ("POST", "/issue", gateway.as_str(), true),
        ("POST", "/issue", MASTER, false),
        ("GET", "/certificates/subjects", gateway.as_str(), true),
        ("GET", "/certificates/subjects", MASTER, false),
        (
            "POST",
            "/revoke/00000000-0000-0000-0000-000000000001",
            auth.as_str(),
            true,
        ),
        ("GET", "/configs", gateway.as_str(), true),
        ("PUT", "/configs/mazbri-gateway", gateway.as_str(), true),
        ("GET", "/nodes/mazbri-gateway", gateway.as_str(), true),
        ("POST", "/nodes/register", wait.as_str(), true),
        (
            "POST",
            "/renew/00000000-0000-0000-0000-000000000001",
            wait.as_str(),
            true,
        ),
        (
            "POST",
            "/renew/00000000-0000-0000-0000-000000000001",
            gateway.as_str(),
            false,
        ),
    ];
    assert_enforce_cases(&app, &cases).await;
    let (subjects_status, subjects_body) = call(
        &app,
        request("GET", "/certificates/subjects", Some(MASTER), b""),
    )
    .await;
    assert_ne!(
        subjects_status,
        StatusCode::BAD_REQUEST,
        "subjects route must not collide with /certificates/{{id}} UUID extractor: {subjects_body}"
    );
}

#[tokio::test]
async fn enforce_matrix_covers_keyring_and_revoked_serials() {
    let app = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    let gateway = token("mazbri-gateway");
    let bypass = token("mazbri-bypass");
    let auth = token("mazbri-auth");
    let cbpro_ext = token("mazbri-cbpro-ext");
    let cbpro = token("mazbri-cbpro");
    let wait = token("mazbri-wait-deps");
    let cases = [
        (
            "GET",
            "/authorizations/root/materials/keyring",
            gateway.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            bypass.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            MASTER,
            false,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            auth.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            cbpro_ext.as_str(),
            false,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            cbpro.as_str(),
            true,
        ),
        (
            "GET",
            "/authorizations/root/materials/keyring",
            wait.as_str(),
            true,
        ),
        ("GET", "/certificates/revoked-serials", auth.as_str(), false),
        ("GET", "/certificates/revoked-serials", wait.as_str(), true),
    ];
    for (method, uri, bearer, expect_deny) in cases {
        let (status, body) = call(&app, request(method, uri, Some(bearer), b"")).await;
        assert_eq!(
            denied(status, &body),
            expect_deny,
            "{method} {uri} => {status} {body}"
        );
    }
}

#[tokio::test]
async fn unknown_paths_are_404_not_scope_denials() {
    for mode in [ScopeMode::Audit, ScopeMode::Enforce] {
        let app = build_app(mode, ActorMode::Lenient);
        for bearer in [None, Some(MASTER), Some(token("mazbri-gateway").as_str())] {
            let (status, body) = call(&app, request("GET", "/does-not-exist", bearer, b"")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{mode:?} {bearer:?} {body}");
            assert!(!body.contains("insufficient_scope"), "{body}");
            assert!(!body.contains("scope violation"), "{body}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn audit_mode_allows_and_logs_caller_not_token() {
    let app = build_app(ScopeMode::Audit, ActorMode::Lenient);
    let gateway = token("mazbri-gateway");
    let logs = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || LogBuf(Arc::clone(&writer)))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/revoke/00000000-0000-0000-0000-000000000001",
            Some(&gateway),
            b"",
        ),
    )
    .await;
    drop(guard);
    assert!(
        !denied(status, &body),
        "audit must not 403: {status} {body}"
    );
    let text = String::from_utf8(logs.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .expect("logs");
    assert!(text.contains("mazbri-gateway"), "{text}");
    assert!(text.contains("scope violation"), "{text}");
    assert!(!text.contains(&gateway), "log leaked token: {text}");
    assert!(!text.contains(MASTER), "log leaked master: {text}");
}

#[tokio::test]
async fn ownership_checks_follow_scope_mode() {
    let register = br#"{"service_name":"mazbri-gateway","ip":"127.0.0.1","port":9000,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":null}"#;
    let heartbeat =
        br#"{"service_name":"mazbri-auth","config_version":0,"ip":"127.0.0.1","port":9000}"#;
    let enforce = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    let gateway = token("mazbri-gateway");
    let (status, body) = call(
        &enforce,
        request("POST", "/nodes/register", Some(&gateway), register),
    )
    .await;
    assert!(!denied(status, &body), "own register: {status} {body}");
    let (status, body) = call(
        &enforce,
        request("POST", "/nodes/heartbeat", Some(&gateway), heartbeat),
    )
    .await;
    assert!(denied(status, &body), "foreign heartbeat: {status} {body}");
    let audit = build_app(ScopeMode::Audit, ActorMode::Lenient);
    let (status, body) = call(
        &audit,
        request("POST", "/nodes/heartbeat", Some(&gateway), heartbeat),
    )
    .await;
    assert!(!denied(status, &body), "audit ownership: {status} {body}");
}

#[tokio::test]
async fn empty_renew_body_is_not_unsupported_media_type() {
    let app = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/renew/00000000-0000-0000-0000-000000000001",
            Some(MASTER),
            b"",
        ),
    )
    .await;
    assert_ne!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert!(!denied(status, &body), "{status} {body}");
}

const CERT_ID: &str = "00000000-0000-0000-0000-000000000001";

/// 结构完整、但只能用 v1 公钥验证的声明（本测试不配置 v1 公钥）。
fn unverifiable_v1_claim() -> String {
    format!("v1.e30.{}", "A".repeat(86))
}

fn with_actor(mut request: Request<Body>, claim: &str) -> Request<Body> {
    request.headers_mut().insert(
        mazbri_audit::actor::ACTOR_HEADER,
        claim.parse().expect("header"),
    );
    request
}

/// 不带操作人声明时，两项开关四种组合下的结果。
/// "pass" 指既不是 401（声明）也不是 403（权限），测试环境没有数据库，处理器随后报错。
#[tokio::test]
async fn scope_and_actor_switches_are_independent() {
    let gateway = token("mazbri-gateway");
    let wait = token("mazbri-wait-deps");
    let renew = format!("/renew/{CERT_ID}");
    let revoke = format!("/revoke/{CERT_ID}");
    for scope_mode in [ScopeMode::Audit, ScopeMode::Enforce] {
        for actor_mode in [ActorMode::Lenient, ActorMode::Strict] {
            let app = build_app(scope_mode, actor_mode);
            let combo = format!("{}+{}", scope_mode.as_str(), actor_mode.as_str());
            let strict = actor_mode == ActorMode::Strict;
            let enforce = scope_mode == ScopeMode::Enforce;
            // 服务撤销（mgmt-only，无归属校验）：strict 要声明，enforce 拒绝。
            let (status, body) = call(&app, request("POST", &revoke, Some(&gateway), b"")).await;
            if strict {
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{combo} revoke: {body}");
            } else if enforce {
                assert!(denied(status, &body), "{combo} revoke: {status} {body}");
            } else {
                assert!(
                    status != StatusCode::UNAUTHORIZED && !denied(status, &body),
                    "{combo} revoke: {status} {body}"
                );
            }
            // 服务续期（处理器校验归属）：四种组合都放到处理器。
            let (status, body) = call(&app, request("POST", &renew, Some(&gateway), b"")).await;
            assert!(
                status != StatusCode::UNAUTHORIZED && !denied(status, &body),
                "{combo} service renew: {status} {body}"
            );
            // wait-deps / Admin 续期没有归属豁免：strict 下都要声明。
            let (status, body) = call(&app, request("POST", &renew, Some(&wait), b"")).await;
            if strict {
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{combo} wait renew: {body}"
                );
            } else if enforce {
                assert!(denied(status, &body), "{combo} wait renew: {status} {body}");
            }
            let (status, body) = call(&app, request("POST", &renew, Some(MASTER), b"")).await;
            if strict {
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{combo} admin renew: {body}"
                );
            } else {
                assert!(
                    status != StatusCode::UNAUTHORIZED && !denied(status, &body),
                    "{combo} admin renew: {status} {body}"
                );
            }
        }
    }
}

async fn probe(axum::Extension(scope): axum::Extension<crate::token::ScopeContext>) -> String {
    format!("{}/{}", scope.mode.as_str(), scope.owner_mode.as_str())
}

/// 真实的审计层 + 认证层，处理器只回显 `ScopeContext` 里的两个模式。
fn probe_app(scope_mode: ScopeMode, actor_mode: ActorMode) -> axum::Router {
    use axum::middleware::from_fn_with_state;
    use axum::routing::post;
    let tokens = Arc::new(TokenTable::from_masters(MASTER, None).expect("tokens"));
    let audit_config = CertAuditConfig {
        actor_mode,
        ..CertAuditConfig::default()
    };
    let (audit, _) = CertAudit::start(
        &audit_config,
        std::env::temp_dir().as_path(),
        None,
        Arc::clone(&tokens),
    )
    .expect("audit");
    axum::Router::new()
        .route("/renew/{id}", post(probe))
        .route("/revoke/{id}", post(probe))
        .route_layer(from_fn_with_state(
            Arc::new(AuthState::new(tokens, scope_mode)),
            crate::auth::auth_middleware,
        ))
        .layer(from_fn_with_state(audit, crate::audit::audit_middleware))
}

/// strict + audit 下服务凭归属豁免续期时，归属校验被强制为 enforce（只能续期自己的证书）；
/// 其它情况下归属校验沿用 `scope_mode`。
#[tokio::test]
async fn strict_owner_exemption_forces_owner_enforcement() {
    let gateway = token("mazbri-gateway");
    let renew = format!("/renew/{CERT_ID}");
    let cases = [
        (ScopeMode::Audit, ActorMode::Lenient, "audit/audit"),
        (ScopeMode::Audit, ActorMode::Strict, "audit/enforce"),
        (ScopeMode::Enforce, ActorMode::Lenient, "enforce/enforce"),
        (ScopeMode::Enforce, ActorMode::Strict, "enforce/enforce"),
    ];
    for (scope_mode, actor_mode, expected) in cases {
        let app = probe_app(scope_mode, actor_mode);
        let (status, body) = call(&app, request("POST", &renew, Some(&gateway), b"")).await;
        assert_eq!(status, StatusCode::OK, "{expected}: {body}");
        assert_eq!(body, expected);
    }
    // Admin 带不上豁免，lenient 下归属模式沿用 scope_mode。
    let app = probe_app(ScopeMode::Audit, ActorMode::Lenient);
    let (_, body) = call(&app, request("POST", &renew, Some(MASTER), b"")).await;
    assert_eq!(body, "audit/audit");
}

/// 已退役的 v1. 声明按畸形声明直接拒绝，不再兼容。
#[tokio::test]
async fn legacy_v1_claim_is_rejected_as_malformed() {
    let gateway = token("mazbri-gateway");
    let claim = unverifiable_v1_claim();
    let app = probe_app(ScopeMode::Audit, ActorMode::Strict);
    for (uri, bearer) in [
        (format!("/renew/{CERT_ID}"), gateway.as_str()),
        (format!("/revoke/{CERT_ID}"), MASTER),
    ] {
        let (status, body) = call(
            &app,
            with_actor(request("POST", &uri, Some(bearer), b""), &claim),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
        assert!(body.contains("actor_malformed"), "{uri}: {body}");
    }
}

/// 认证层被挂到 fallback 上（拿不到 `MatchedPath`）时不能放行越权：
/// enforce 只放行 Admin，audit 告警放行。
fn fallback_app(scope_mode: ScopeMode) -> axum::Router {
    let tokens = Arc::new(TokenTable::from_masters(MASTER, None).expect("tokens"));
    let auth_state = Arc::new(AuthState::new(tokens, scope_mode));
    axum::Router::new()
        .fallback(|| async { StatusCode::OK })
        .layer(axum::middleware::from_fn_with_state(
            auth_state,
            crate::auth::auth_middleware,
        ))
}

#[tokio::test]
async fn missing_matched_path_fails_closed_in_enforce() {
    let gateway = token("mazbri-gateway");
    let wait = token("mazbri-wait-deps");
    let enforce = fallback_app(ScopeMode::Enforce);
    let (status, body) = call(&enforce, request("GET", "/anything", Some(MASTER), b"")).await;
    assert_eq!(status, StatusCode::OK, "admin passes: {body}");
    for bearer in [gateway.as_str(), wait.as_str()] {
        let (status, body) = call(&enforce, request("GET", "/anything", Some(bearer), b"")).await;
        assert!(
            denied(status, &body),
            "no_matched_path must 403: {status} {body}"
        );
    }
    let (status, body) = call(&enforce, request("GET", "/anything", None, b"")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let audit = fallback_app(ScopeMode::Audit);
    let (status, body) = call(&audit, request("GET", "/anything", Some(&gateway), b"")).await;
    assert_eq!(status, StatusCode::OK, "audit warns and passes: {body}");
}

#[derive(Clone)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn authorization_paths_do_not_rewrite_tokens() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for rel in [
        "license_service.rs",
        "base_authorization_service.rs",
        "handlers/license.rs",
    ] {
        let text = std::fs::read_to_string(root.join(rel)).expect("read");
        assert!(!text.contains("recovery_secret"), "{rel}");
        assert!(!text.contains("update_config"), "{rel}");
        assert!(!text.contains("static_tokens"), "{rel}");
    }
}

#[tokio::test]
async fn retired_config_tag_and_category_endpoints_return_404() {
    let app = build_app(ScopeMode::Enforce, ActorMode::Lenient);
    for (method, uri) in [
        ("POST", "/configs/batch/delete"),
        ("POST", "/configs/batch/update"),
        ("POST", "/configs/mazbri-gateway/tags"),
        ("DELETE", "/configs/mazbri-gateway/tags"),
        ("PUT", "/configs/mazbri-gateway/category"),
        ("GET", "/tags"),
        ("POST", "/tags"),
        ("GET", "/tags/00000000-0000-0000-0000-000000000001"),
        ("PUT", "/tags/00000000-0000-0000-0000-000000000001"),
        ("DELETE", "/tags/00000000-0000-0000-0000-000000000001"),
        ("GET", "/categories"),
        ("POST", "/categories"),
        ("GET", "/categories/flat"),
        ("GET", "/categories/00000000-0000-0000-0000-000000000001"),
        ("PUT", "/categories/00000000-0000-0000-0000-000000000001"),
        ("DELETE", "/categories/00000000-0000-0000-0000-000000000001"),
    ] {
        let (status, body) = call(&app, request(method, uri, Some(MASTER), b"{}")).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {uri} should be 404: {body}"
        );
    }
}

#[tokio::test]
async fn business_metrics_endpoint_is_removed() {
    let app = build_app(ScopeMode::default(), ActorMode::default());
    let (status, _) = call(&app, request("GET", "/metrics", None, b"")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, request("GET", "/metrics", Some(MASTER), b"")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn production_default_allows_microservice_lifecycle_without_actor() {
    assert_eq!(ScopeMode::default(), ScopeMode::Enforce);
    assert_eq!(ActorMode::default(), ActorMode::Strict);
    let app = build_app(ScopeMode::default(), ActorMode::default());
    let gateway = token("mazbri-gateway");
    let bypass = token("mazbri-bypass");
    let wait = token("mazbri-wait-deps");

    let valid_register = br#"{"service_name":"mazbri-gateway","ip":"192.168.50.50","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":"http://192.168.50.50:9000/health"}"#;
    let valid_heartbeat =
        br#"{"service_name":"mazbri-gateway","config_version":0,"ip":"192.168.50.50","port":8080}"#;
    for (method, uri, bearer, payload) in [
        ("GET", "/configs/mazbri-gateway", gateway.as_str(), &b""[..]),
        (
            "GET",
            "/certificates/by-subject/mazbri-gateway",
            gateway.as_str(),
            &b""[..],
        ),
        (
            "POST",
            "/renew/00000000-0000-0000-0000-000000000001",
            gateway.as_str(),
            &b""[..],
        ),
        (
            "POST",
            "/nodes/register",
            gateway.as_str(),
            &valid_register[..],
        ),
        (
            "POST",
            "/nodes/heartbeat",
            gateway.as_str(),
            &valid_heartbeat[..],
        ),
        ("GET", "/nodes", gateway.as_str(), &b""[..]),
        ("GET", "/nodes", wait.as_str(), &b""[..]),
        (
            "GET",
            "/authorizations/root/current/materials",
            gateway.as_str(),
            &b""[..],
        ),
        (
            "GET",
            "/authorizations/root/current/materials",
            bypass.as_str(),
            &b""[..],
        ),
        (
            "GET",
            "/authorizations/root/current/materials",
            MASTER,
            &b""[..],
        ),
    ] {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"));
        if !payload.is_empty() {
            builder = builder.header("content-type", "application/json");
        }
        let mut req = builder.body(Body::from(payload.to_vec())).expect("req");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
        let (status, body) = call(&app, req).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && !denied(status, &body),
            "expected {method} {uri} to pass auth+audit, got {status}: {body}"
        );
    }
}

#[tokio::test]
async fn production_default_requires_signed_actor_for_issue() {
    use mazbri_audit::actor::{AUDIENCE_CERT, ActorIdentity, ActorSigner, ISSUER_MGMT};

    let app = build_app(ScopeMode::default(), ActorMode::default());
    let auth = token("mazbri-auth");
    let issue_body = br#"{"subject":"mazbri-gateway","validity_days":365}"#;
    let (status, body) = call(&app, request("POST", "/issue", Some(MASTER), issue_body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("actor_required"), "{body}");

    let (status, _) = call(&app, request("POST", "/issue", Some(&auth), issue_body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let signer = ActorSigner::hmac_v2(MASTER, ISSUER_MGMT);
    let claim = signer.sign(
        AUDIENCE_CERT,
        &ActorIdentity {
            user_id: Some(uuid::Uuid::from_u128(1)),
            username: Some("superadmin".into()),
            role: Some("R_ADMIN".into()),
            request_id: Some("req-issue-1".into()),
            ip: Some("127.0.0.1".into()),
        },
        "POST",
        "/issue",
    );
    let (status, body) = call(
        &app,
        with_actor(request("POST", "/issue", Some(MASTER), issue_body), &claim),
    )
    .await;
    assert!(
        status != StatusCode::UNAUTHORIZED && !denied(status, &body),
        "signed admin /issue should pass auth+audit: {status} {body}"
    );
}

#[tokio::test]
async fn pagination_validity_and_node_health_url_boundaries_return_400() {
    use mazbri_audit::actor::{AUDIENCE_CERT, ActorIdentity, ActorSigner, ISSUER_MGMT};

    let app = build_app(ScopeMode::Enforce, ActorMode::Strict);
    let signer = ActorSigner::hmac_v2(MASTER, ISSUER_MGMT);
    let admin_actor = ActorIdentity {
        user_id: Some(uuid::Uuid::from_u128(1)),
        username: Some("superadmin".into()),
        role: Some("R_ADMIN".into()),
        request_id: Some("req-bounds-1".into()),
        ip: Some("127.0.0.1".into()),
    };

    // S01-4: 分页 limit=0 / limit=201 / offset=-1 返回 400
    for bad_uri in [
        "/certificates?offset=10&limit=0",
        "/certificates?limit=-5",
        "/certificates?limit=201",
        "/certificates?offset=-1",
    ] {
        let (status, body) = call(&app, request("GET", bad_uri, Some(MASTER), b"")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_uri}: {body}");
    }

    // S01-4: issue / renew 非法 validity_days 返回 400（零 Panic）
    for bad_issue in [
        &br#"{"subject":"mazbri-gateway","validity_days":-5}"#[..],
        &br#"{"subject":"mazbri-gateway","validity_days":0}"#[..],
        &br#"{"subject":"mazbri-gateway","validity_days":3651}"#[..],
        &br#"{"subject":"mazbri-gateway","validity_days":9223372036854775807}"#[..],
    ] {
        let claim = signer.sign(AUDIENCE_CERT, &admin_actor, "POST", "/issue");
        let (status, body) = call(
            &app,
            with_actor(request("POST", "/issue", Some(MASTER), bad_issue), &claim),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    let gateway = token("mazbri-gateway");
    let renew_uri = format!("/renew/{CERT_ID}");
    for bad_renew in [
        &br#"{"validity_days":-5}"#[..],
        &br#"{"validity_days":0}"#[..],
        &br#"{"validity_days":3651}"#[..],
        &br#"{"validity_days":9223372036854775807}"#[..],
    ] {
        let (status, body) =
            call(&app, request("POST", &renew_uri, Some(&gateway), bad_renew)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    // S02-6: 节点注册非法 IP 或非法 health_check_url 返回 400
    for bad_register in [
        &br#"{"service_name":"mazbri-gateway","ip":"bad-ip","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":null}"#[..],
        &br#"{"service_name":"mazbri-gateway","ip":"192.168.50.50","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":"http://192.168.50.51:9000/health"}"#[..],
        &br#"{"service_name":"mazbri-gateway","ip":"192.168.50.50","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":"http://user:pw@192.168.50.50:9000/health"}"#[..],
        &br#"{"service_name":"mazbri-gateway","ip":"192.168.50.50","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":"http://192.168.50.50:9000/health?x=1"}"#[..],
        &br#"{"service_name":"mazbri-gateway","ip":"192.168.50.50","port":8080,"started_at":1,"config_version":0,"config_md5":"abc","health_check_url":"http://192.168.50.50:9000/metrics"}"#[..],
    ] {
        let (status, body) = call(
            &app,
            request("POST", "/nodes/register", Some(&gateway), bad_register),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}
