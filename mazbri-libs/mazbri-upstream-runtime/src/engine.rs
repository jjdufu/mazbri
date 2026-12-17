//! Core invoke pipeline: validate spec → ssrf → auth profile → adapter.invoke.
use mazbri_core::num::SaturatingFrom;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::Instrument as _;

use mazbri_core::{AdapterKind, UpstreamTlsSpec};
use mazbri_crypto::AlgorithmRegistry;

use crate::adapters::{
    AdapterCtx, AdapterOutcome, effective_invalidation, invoke_adapter, merge_request_headers,
};
use crate::auth::{AppliedAuth, apply_auth, issued_token_key, token_cache_key};
use crate::crypto_pipeline::pipeline_keys_from_credentials;
use crate::http_call::read_body_bounded;
use crate::mask::{mask_headers, redact_body_preview};
use crate::observe::{
    NoopObserver, RetryKind, RetryLog, RetryOutcome, RuntimeEvent, RuntimeObserver,
    token_fingerprint, warn_budget_exhausted,
};
use crate::retry_budget::{RetryBudget, RetryBudgets};
use crate::token_cache::{StaleEvict, TokenCache};
use crate::types::{
    AuthRejection, ExecuteError, ExecuteMode, InvokeInput, InvokeResult, RetryReason, RetrySkip,
    StageResult, StageSummary, StageTiming, UpstreamMeta, WireClock,
};
use mazbri_core::net::ssrf::{SsrfChecker, extract_ssrf_error};

/// 运行时参数（bypass `[upstream]` 与 mgmt `[connector_probe.runtime]` 同一套语义）。
///
/// 默认值与 bypass 配置的默认值一致；服务启动时从各自配置构造后经
/// [`RuntimeEngine::with_options`] 注入。
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeOptions {
    pub ws_handshake_timeout: Duration,
    /// 全局 `ws_unary` 并发上限（失败快，不排队）。
    pub ws_max_concurrent: u32,
    /// 每池键（`base_url` + path + auth 指纹）并发上限。
    pub ws_max_concurrent_per_key: u32,
    /// 每键空闲连接上限。
    pub ws_pool_max_idle_per_key: u32,
    /// 空闲连接 TTL；借出时丢弃过期连接。
    pub ws_pool_idle_ttl: Duration,
    /// 出站 gRPC 并发上限。
    pub grpc_max_concurrency: u32,
    /// 上游换票响应既没有配置的过期字段、也没有 `expires_in` 时的缓存时长。
    pub token_default_ttl: Duration,
    /// 令牌提前视为过期的余量。
    pub token_refresh_skew: Duration,
    /// 认证被拒后作废令牌、换票并重试一次。
    pub auth_retry_enabled: bool,
    /// 复用的 WS 连接在回复前断开时，换新连接重试一次。
    pub ws_stale_retry_enabled: bool,
    /// 借出空闲 WS 连接前做非阻塞存活检查。
    pub ws_liveness_check_on_checkout: bool,
    /// 重试预算：窗口内重试数 / 首次请求数的上限。
    pub retry_budget_ratio: f64,
    /// 低流量时窗口内保底允许的重试次数。
    pub retry_budget_min_per_window: u32,
    /// 重试预算的统计窗口。
    pub retry_budget_window: Duration,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            ws_handshake_timeout: Duration::from_secs(10),
            ws_max_concurrent: 32,
            ws_max_concurrent_per_key: 8,
            ws_pool_max_idle_per_key: 4,
            ws_pool_idle_ttl: Duration::from_secs(60),
            grpc_max_concurrency: 512,
            token_default_ttl: Duration::from_secs(3600),
            token_refresh_skew: Duration::from_secs(30),
            auth_retry_enabled: true,
            ws_stale_retry_enabled: true,
            ws_liveness_check_on_checkout: true,
            retry_budget_ratio: 0.2,
            retry_budget_min_per_window: 3,
            retry_budget_window: Duration::from_secs(10),
        }
    }
}

impl RuntimeOptions {
    /// 校验参数取值范围（服务配置加载时调用）。
    ///
    /// # Errors
    ///
    /// WS 限额或时长为 0、`token_refresh_skew` 不小于 `token_default_ttl`、
    /// `retry_budget_ratio` 不在 (0, 1] 或预算窗口为 0 时返回错误说明。
    pub fn validate(&self) -> Result<(), String> {
        if self.ws_handshake_timeout.is_zero() {
            return Err("ws_handshake_timeout_secs must be greater than 0".into());
        }
        if self.ws_max_concurrent == 0
            || self.ws_max_concurrent_per_key == 0
            || self.ws_pool_max_idle_per_key == 0
        {
            return Err("ws_max_concurrent / ws_max_concurrent_per_key / ws_pool_max_idle_per_key must be greater than 0".into());
        }
        if self.ws_pool_idle_ttl.is_zero() {
            return Err("ws_pool_idle_ttl_secs must be greater than 0".into());
        }
        if self.grpc_max_concurrency == 0 {
            return Err("grpc_max_concurrency must be greater than 0".into());
        }
        if self.token_default_ttl.is_zero() {
            return Err("token_default_ttl_secs must be greater than 0".into());
        }
        if self.token_refresh_skew >= self.token_default_ttl {
            return Err("token_refresh_skew_secs must be less than token_default_ttl_secs".into());
        }
        if !(self.retry_budget_ratio > 0.0 && self.retry_budget_ratio <= 1.0) {
            return Err(format!(
                "retry_budget_ratio must be in (0, 1], got {}",
                self.retry_budget_ratio
            ));
        }
        if self.retry_budget_window.is_zero() {
            return Err("retry_budget_window_secs must be greater than 0".into());
        }
        Ok(())
    }

    fn ws_pool_config(&self) -> crate::ws_pool::WsPoolConfig {
        crate::ws_pool::WsPoolConfig {
            handshake_timeout: self.ws_handshake_timeout,
            max_concurrent: self.ws_max_concurrent.max(1),
            max_concurrent_per_key: self.ws_max_concurrent_per_key.max(1),
            max_idle_per_key: self.ws_pool_max_idle_per_key.max(1),
            idle_ttl: self.ws_pool_idle_ttl,
            liveness_check_on_checkout: self.ws_liveness_check_on_checkout,
        }
    }

    fn retry_budgets(&self) -> RetryBudgets {
        RetryBudgets::new(
            self.retry_budget_ratio,
            self.retry_budget_min_per_window,
            self.retry_budget_window,
        )
    }
}

fn effective_token_cache_key_parts(
    override_key: Option<&str>,
    supplier_id: &str,
    channel_id: &str,
    spec: &mazbri_core::ChannelEgressSpec,
    credentials: &HashMap<String, String>,
) -> String {
    use sha2::{Digest, Sha256};

    let base = override_key.map_or_else(
        || token_cache_key(supplier_id, channel_id, spec),
        str::to_string,
    );
    let mut cred_pairs: Vec<(&str, &str)> = credentials
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    cred_pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut hasher = Sha256::new();
    for (k, v) in cred_pairs {
        hasher.update((k.len() as u64).to_be_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u64).to_be_bytes());
        hasher.update(v.as_bytes());
    }
    if let Some(auth) = spec.auth.as_ref() {
        if let Some(kid) = auth.jwt.as_ref().and_then(|j| j.kid.as_deref()) {
            hasher.update(b":kid:");
            hasher.update((kid.len() as u64).to_be_bytes());
            hasher.update(kid.as_bytes());
        }
        if let Some(ck) = auth.credential_keys.as_ref() {
            let id_alias = ck.id.as_deref().unwrap_or("");
            let sec_alias = ck.secret.as_deref().unwrap_or("");
            hasher.update(b":ck:");
            hasher.update((id_alias.len() as u64).to_be_bytes());
            hasher.update(id_alias.as_bytes());
            hasher.update((sec_alias.len() as u64).to_be_bytes());
            hasher.update(sec_alias.as_bytes());
        }
    }
    let digest = hex::encode(hasher.finalize());
    format!("{base}:cred:{}", &digest[..32])
}

fn effective_token_cache_key(input: &InvokeInput) -> String {
    effective_token_cache_key_parts(
        input.cache_key.as_deref(),
        &input.supplier_id,
        &input.channel_id,
        &input.spec,
        &input.credentials,
    )
}

const WS_WARMUP_TOKEN_PREEMPT_LEAD: Duration = Duration::from_secs(60);

/// 单条渠道无副作用预热结果。
#[derive(Debug, Clone, Default)]
pub struct ChannelWarmupOutcome {
    pub token_warmed: bool,
    pub ws_connections_warmed: usize,
}

const MAX_CACHED_TLS_CLIENTS: usize = 128;
pub const DEFAULT_HTTP_POOL_MAX_IDLE_PER_HOST: usize = 512;
pub const DEFAULT_HTTP_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_HTTP_POOL_MAX_IDLE_PER_HOST: usize = 4096;
const MAX_WARMUP_RESPONSE_BYTES: usize = 64 * 1024;

/// 出站 HTTP 客户端连接池与并发握手限流默认参数（统一注入默认 `client`、`h2c_client` 与自定义 TLS 缓存池）。
#[derive(Debug, Clone)]
pub struct HttpClientDefaults {
    pub user_agent: String,
    pub connect_timeout: Duration,
    pub timeout: Duration,
    pub pool_max_idle_per_host: usize,
    pub pool_idle_timeout: Duration,
    max_concurrent_connects: Option<usize>,
    connect_limiter: Option<tower::limit::GlobalConcurrencyLimitLayer>,
}

impl Default for HttpClientDefaults {
    fn default() -> Self {
        Self {
            user_agent: "reqwest".to_string(),
            connect_timeout: Duration::from_secs(3),
            timeout: Duration::from_secs(15),
            pool_max_idle_per_host: DEFAULT_HTTP_POOL_MAX_IDLE_PER_HOST,
            pool_idle_timeout: DEFAULT_HTTP_POOL_IDLE_TIMEOUT,
            max_concurrent_connects: None,
            connect_limiter: None,
        }
    }
}

impl HttpClientDefaults {
    #[must_use]
    pub fn new(
        user_agent: impl Into<String>,
        connect_timeout: Duration,
        timeout: Duration,
    ) -> Self {
        Self {
            user_agent: user_agent.into(),
            connect_timeout,
            timeout,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_pool_max_idle_per_host(mut self, max_idle: usize) -> Self {
        self.pool_max_idle_per_host = max_idle.clamp(1, MAX_HTTP_POOL_MAX_IDLE_PER_HOST);
        self
    }

    #[must_use]
    pub fn with_pool_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.pool_idle_timeout = idle_timeout;
        self
    }

    #[must_use]
    pub fn with_max_concurrent_connects(mut self, max_connects: Option<usize>) -> Self {
        let normalized = max_connects.filter(|&n| n > 0);
        self.max_concurrent_connects = normalized;
        self.connect_limiter = normalized.map(tower::limit::GlobalConcurrencyLimitLayer::new);
        self
    }

    #[must_use]
    pub fn max_concurrent_connects(&self) -> Option<usize> {
        self.max_concurrent_connects
    }

    #[must_use = "the returned ClientBuilder must be used to keep SSRF protections and pool limits"]
    pub fn configure_builder(
        &self,
        ssrf: &SsrfChecker,
        builder: reqwest::ClientBuilder,
    ) -> reqwest::ClientBuilder {
        let mut builder = ssrf.configure_http_client(
            builder
                .timeout(self.timeout)
                .connect_timeout(self.connect_timeout)
                .user_agent(&self.user_agent)
                .pool_max_idle_per_host(
                    self.pool_max_idle_per_host
                        .clamp(1, MAX_HTTP_POOL_MAX_IDLE_PER_HOST),
                )
                .pool_idle_timeout(self.pool_idle_timeout)
                .tcp_nodelay(true)
                .tcp_keepalive(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none()),
        );
        if let Some(ref limiter) = self.connect_limiter {
            builder = builder.connector_layer(limiter.clone());
        }
        builder
    }

    /// 构建应用了 SSRF 防护、连接池参数与并发握手限流器的出站 [`reqwest::Client`]。
    ///
    /// # Errors
    ///
    /// 当底层 TLS 或 HTTP 客户端初始化失败时返回 [`reqwest::Error`]。
    pub fn build_client(&self, ssrf: &SsrfChecker) -> Result<reqwest::Client, reqwest::Error> {
        self.configure_builder(ssrf, reqwest::Client::builder())
            .build()
    }
}

/// 单个上游接入面保活预热目标（仅允许无副作用 HTTP 探测）。
#[derive(Debug, Clone, Copy)]
pub struct WarmTargetSpec<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub connections: usize,
    pub h2c: bool,
    pub tls: Option<&'a UpstreamTlsSpec>,
    pub probe_timeout: Duration,
}

fn has_connection_close(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get_all(reqwest::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
}

async fn send_warmup_probe(
    client: &reqwest::Client,
    method: &reqwest::Method,
    url: &str,
    timeout: Duration,
    force_h2: bool,
) -> Result<Option<http::Version>, ExecuteError> {
    let mut req = client.request(method.clone(), url).timeout(timeout);
    if force_h2 {
        req = req.version(http::Version::HTTP_2);
    }
    let resp = req.send().await.map_err(|e| {
        if let Some(ssrf_msg) = extract_ssrf_error(&e) {
            ExecuteError::SsrfBlocked(ssrf_msg)
        } else {
            ExecuteError::UpstreamTransport(e.to_string())
        }
    })?;
    let version = resp.version();
    let closing = has_connection_close(resp.headers());
    let _ = read_body_bounded(resp, MAX_WARMUP_RESPONSE_BYTES).await?;
    Ok((!closing).then_some(version))
}

#[derive(Clone)]
pub struct RuntimeEngine {
    client: Arc<reqwest::Client>,
    h2c_client: Arc<reqwest::Client>,
    tls_clients: Arc<Mutex<HashMap<[u8; 32], Arc<reqwest::Client>>>>,
    http_defaults: HttpClientDefaults,
    ssrf: SsrfChecker,
    token_cache: Arc<TokenCache>,
    options: RuntimeOptions,
    ws_pool: Arc<crate::ws_pool::WsPool>,
    grpc_semaphore: Arc<tokio::sync::Semaphore>,
    /// 按令牌缓存键分桶的重试预算（同一键的认证重试与 WS 陈旧连接重试共用一个桶）。
    retry_budgets: Arc<RetryBudgets>,
    observer: Arc<dyn RuntimeObserver>,
}

fn build_h2c_client(ssrf: &SsrfChecker, defaults: &HttpClientDefaults) -> Arc<reqwest::Client> {
    let built = defaults
        .configure_builder(ssrf, reqwest::Client::builder().http2_prior_knowledge())
        .build()
        .unwrap_or_else(|_| {
            ssrf.build_safe_http_client(defaults.connect_timeout, defaults.timeout)
                .unwrap_or_else(|_| {
                    mazbri_core::net::build_internal_http_client(
                        defaults.timeout,
                        defaults.connect_timeout,
                    )
                    .expect("fallback internal HTTP client")
                })
        });
    Arc::new(built)
}

impl RuntimeEngine {
    /// 以默认 [`RuntimeOptions`] 构造；服务启动时再经 [`Self::with_options`] 注入配置。
    #[must_use]
    pub fn new(client: Arc<reqwest::Client>, ssrf: SsrfChecker) -> Self {
        let options = RuntimeOptions::default();
        let http_defaults = HttpClientDefaults::default();
        let h2c_client = build_h2c_client(&ssrf, &http_defaults);
        let ws_pool = Arc::new(crate::ws_pool::WsPool::new(options.ws_pool_config()));
        let grpc_semaphore = Arc::new(tokio::sync::Semaphore::new(
            usize::try_from(options.grpc_max_concurrency.max(1)).unwrap_or(512),
        ));
        Self {
            client,
            h2c_client,
            tls_clients: Arc::new(Mutex::new(HashMap::new())),
            http_defaults,
            ssrf,
            token_cache: Arc::new(TokenCache::new(options.token_refresh_skew)),
            retry_budgets: Arc::new(options.retry_budgets()),
            options,
            ws_pool,
            grpc_semaphore,
            observer: Arc::new(NoopObserver),
        }
    }

    /// 注入 `h2c_client` 与自定义 TLS 连接池复用的基础 HTTP 连接池和并发握手限流参数。
    #[must_use]
    pub fn with_http_client_defaults(mut self, defaults: HttpClientDefaults) -> Self {
        self.http_defaults = defaults;
        self.h2c_client = build_h2c_client(&self.ssrf, &self.http_defaults);
        self
    }

    #[must_use]
    pub fn http_client_defaults(&self) -> &HttpClientDefaults {
        &self.http_defaults
    }

    /// 按可选自定义 TLS 规格解析共享出站 [`reqwest::Client`] 连接池（无自定义 TLS 时返回默认共享客户端）。
    ///
    /// # Errors
    ///
    /// 当自定义 CA 证书或客户端 mTLS 身份 PEM 非法，或底层客户端构建失败时返回 [`ExecuteError::SpecInvalid`]。
    pub fn resolve_http_client(
        &self,
        tls: Option<&UpstreamTlsSpec>,
    ) -> Result<Arc<reqwest::Client>, ExecuteError> {
        let Some(spec) = tls.filter(|t| !t.is_empty()) else {
            return Ok(self.client.clone());
        };
        let fp = spec.fingerprint_bytes();
        if let Ok(guard) = self.tls_clients.lock()
            && let Some(cached) = guard.get(&fp)
        {
            return Ok(cached.clone());
        }

        let mut builder = self.http_defaults.configure_builder(
            &self.ssrf,
            reqwest::Client::builder().danger_accept_invalid_certs(spec.insecure_skip_verify),
        );

        if let Some(ca_pem) = spec
            .ca_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let certs = reqwest::Certificate::from_pem_bundle(ca_pem.as_bytes()).map_err(|e| {
                ExecuteError::SpecInvalid(format!("invalid upstream CA PEM certificate: {e}"))
            })?;
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }

        let cert_pem = spec
            .client_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key_pem = spec
            .client_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(cert), Some(key)) = (cert_pem, key_pem) {
            let combined = format!("{cert}\n{key}");
            let identity = reqwest::Identity::from_pem(combined.as_bytes()).map_err(|e| {
                ExecuteError::SpecInvalid(format!(
                    "invalid upstream mTLS client certificate or key PEM: {e}"
                ))
            })?;
            builder = builder.identity(identity);
        }

        let built = Arc::new(builder.build().map_err(|e| {
            ExecuteError::SpecInvalid(format!("build upstream TLS HTTP client failed: {e}"))
        })?);

        if let Ok(mut guard) = self.tls_clients.lock() {
            if let Some(existing) = guard.get(&fp) {
                return Ok(existing.clone());
            }
            if guard.len() >= MAX_CACHED_TLS_CLIENTS {
                guard.clear();
            }
            guard.insert(fp, built.clone());
        }
        Ok(built)
    }

    /// 按协议语义异步预热目标上游连接池：
    /// - `h2c` 或 TLS ALPN 协商为 `HTTP/2` 的目标单连接多路复用，单次探测保活即可；
    /// - `HTTP/1.1` 目标按 `target.connections` 并发发送无副作用轻量探测，读尽响应体且确认无 `Connection: close` 后归池。
    ///
    /// # Errors
    ///
    /// 当方法非法、URL 命中 SSRF 拦截、自定义 TLS 客户端构造失败或全部探测传输失败时返回 [`ExecuteError`]。
    pub async fn warm_http_target(
        &self,
        target: WarmTargetSpec<'_>,
    ) -> Result<usize, ExecuteError> {
        if let Err(e) = self.ssrf.validate_url_syntax_and_literal(target.url) {
            return Err(ExecuteError::SsrfBlocked(e.to_string()));
        }
        let method_trimmed = target.method.trim();
        if !method_trimmed.eq_ignore_ascii_case("GET")
            && !method_trimmed.eq_ignore_ascii_case("HEAD")
            && !method_trimmed.eq_ignore_ascii_case("OPTIONS")
        {
            return Err(ExecuteError::InvalidMethod(format!(
                "warmup method '{}' must be GET, HEAD, or OPTIONS",
                target.method
            )));
        }
        let method = reqwest::Method::from_bytes(method_trimmed.to_ascii_uppercase().as_bytes())
            .map_err(|e| ExecuteError::InvalidMethod(format!("invalid warmup HTTP method: {e}")))?;
        let desired = target.connections.clamp(
            1,
            self.http_defaults
                .pool_max_idle_per_host
                .clamp(1, MAX_HTTP_POOL_MAX_IDLE_PER_HOST),
        );
        if target.h2c {
            let outcome = send_warmup_probe(
                &self.h2c_client,
                &method,
                target.url,
                target.probe_timeout,
                true,
            )
            .await?;
            return Ok(usize::from(outcome.is_some()));
        }
        let client = self.resolve_http_client(target.tls)?;
        let first =
            send_warmup_probe(&client, &method, target.url, target.probe_timeout, false).await?;
        let Some(version) = first else {
            return Ok(0);
        };
        if version == http::Version::HTTP_2 || desired == 1 {
            return Ok(1);
        }
        let results =
            futures_util::future::join_all((0..desired).map(|_| {
                send_warmup_probe(&client, &method, target.url, target.probe_timeout, false)
            }))
            .await;
        let mut pooled = 0usize;
        let mut last_err = None;
        for res in results {
            match res {
                Ok(Some(_)) => pooled += 1,
                Ok(None) => {}
                Err(e) => last_err = Some(e),
            }
        }
        if pooled == 0
            && let Some(err) = last_err
        {
            return Err(err);
        }
        Ok(pooled)
    }

    /// 注入内部事件观测者（服务据此记录指标）。
    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn RuntimeObserver>) -> Self {
        self.observer = observer;
        self
    }

    /// 注入运行时参数：按新参数重建 WS 池、令牌缓存与重试预算（仅在启动时调用）。
    #[must_use]
    pub fn with_options(mut self, options: RuntimeOptions) -> Self {
        self.ws_pool = Arc::new(crate::ws_pool::WsPool::new(options.ws_pool_config()));
        self.grpc_semaphore = Arc::new(tokio::sync::Semaphore::new(
            usize::try_from(options.grpc_max_concurrency.max(1)).unwrap_or(512),
        ));
        self.token_cache = Arc::new(TokenCache::new(options.token_refresh_skew));
        self.retry_budgets = Arc::new(options.retry_budgets());
        self.options = options;
        self
    }

    #[must_use]
    pub fn options(&self) -> &RuntimeOptions {
        &self.options
    }

    #[must_use]
    pub fn ws_pool(&self) -> Arc<crate::ws_pool::WsPool> {
        self.ws_pool.clone()
    }

    #[must_use]
    pub fn token_cache(&self) -> Arc<TokenCache> {
        self.token_cache.clone()
    }

    #[must_use]
    pub fn ssrf(&self) -> &SsrfChecker {
        &self.ssrf
    }

    #[must_use]
    pub fn client(&self) -> Arc<reqwest::Client> {
        self.client.clone()
    }

    /// Code-free invoke: tenant JSON + channel egress spec.
    pub async fn invoke(&self, input: InvokeInput) -> InvokeResult {
        let retry_log = RetryLog::default();
        let mut result = self.invoke_inner(&input, &retry_log).await;
        result.retry_reasons = retry_log.take();
        result.internal_retries = u32::try_from(result.retry_reasons.len()).unwrap_or(u32::MAX);
        result
    }

    async fn invoke_inner(&self, input: &InvokeInput, retry_log: &RetryLog) -> InvokeResult {
        let mut trace = Trace::new(input);
        let base_url = match self.preflight(input, &mut trace) {
            Ok(url) => url,
            Err(fail) => return trace.fail(fail),
        };
        if matches!(input.mode, ExecuteMode::TransformPreview) {
            return transform_preview(input, base_url, trace);
        }
        let cache_key = effective_token_cache_key(input);
        let budget = self.retry_budgets.for_key(&cache_key);
        budget.record_request();
        let first = self
            .attempt(input, &base_url, &cache_key, &mut trace, retry_log)
            .await;
        let (rejection, mut first_result) = match first {
            AttemptOutcome::AuthRejected(rejection, result) => (rejection, result),
            AttemptOutcome::Done(result) => return *result,
            AttemptOutcome::Failed(fail) => return trace.fail(fail),
        };
        let kind = input.spec.adapter_kind().ok();
        self.note_rejection(input, kind, &rejection);
        if let Some(skip) = self
            .auth_retry_gate(input, kind, &budget, &cache_key, &rejection)
            .await
        {
            // 不重试时与「重试后仍被拒」同一口径：UPSTREAM_AUTH_REJECTED（平台侧上游故障，不计费）。
            let message = format!(
                "upstream rejected credentials, retry skipped (trigger={}, reason={})",
                rejection.trigger,
                skip.label()
            );
            let mut result = trace.auth_rejected(message, *first_result);
            result.retry_skipped = Some(skip);
            return result;
        }
        // 认证被拒说明上游未执行业务，换票后重放是安全的；只重试一次，不递归。
        retry_log.push(RetryReason::AuthRejected(rejection.trigger));
        trace.stages = std::mem::take(&mut first_result.stages);
        trace.timings = std::mem::take(&mut first_result.stage_timings);
        trace.retry_round = true;
        let second = self
            .attempt(input, &base_url, &cache_key, &mut trace, retry_log)
            .await;
        let (outcome, result) = match second {
            AttemptOutcome::AuthRejected(again, result) => {
                self.note_rejection(input, kind, &again);
                let message = format!(
                    "upstream rejected credentials after token refresh (trigger={})",
                    again.trigger
                );
                let result = trace.auth_rejected(message, *result);
                (RetryOutcome::RejectedAgain, result)
            }
            AttemptOutcome::Done(result) => (RetryOutcome::Ok, *result),
            AttemptOutcome::Failed(fail) => (RetryOutcome::Failed, trace.fail(fail)),
        };
        self.note_auth_retry(input, kind, outcome, None);
        result
    }

    /// 认证被拒：记事件，并打一条只含令牌指纹的日志。
    fn note_rejection(
        &self,
        input: &InvokeInput,
        kind: Option<AdapterKind>,
        rejection: &AuthRejection,
    ) {
        if let Some(adapter) = kind {
            self.observer.on_event(RuntimeEvent::AuthRejected {
                adapter,
                trigger: rejection.trigger,
            });
        }
        tracing::info!(
            target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
            event = "upstream.auth_rejected",
            channel_id = %input.channel_id,
            adapter = %input.spec.adapter,
            trigger = rejection.trigger.label(),
            token_fp = %token_fingerprint(&rejection.token),
            "upstream rejected credentials"
        );
    }

    /// 认证被拒后决定是否重试，并在放行时作废被拒令牌（跳过时记事件）。
    ///
    /// 预算只由「这一代令牌的首个被拒者」支付：缓存仍是被拒令牌时申请预算，放行即作废；
    /// 缓存已被并发请求换新或作废时直接重放，不消耗预算。这样上游重启后同一渠道的并发
    /// 请求只为一次换票付费，而凭证持续无效时每代令牌仍受预算约束。
    async fn auth_retry_gate(
        &self,
        input: &InvokeInput,
        kind: Option<AdapterKind>,
        budget: &RetryBudget,
        cache_key: &str,
        rejection: &AuthRejection,
    ) -> Option<RetrySkip> {
        let allowed = if self.options.auth_retry_enabled {
            match issued_token_key(cache_key, &input.spec) {
                Ok(Some(key)) => {
                    let decision = self
                        .token_cache
                        .evict_if_current_gated(&key, &rejection.token, || budget.try_acquire())
                        .await;
                    if decision != StaleEvict::Denied {
                        self.observer.on_event(RuntimeEvent::TokenEvict {
                            evicted: decision == StaleEvict::Evicted,
                        });
                    }
                    decision != StaleEvict::Denied
                }
                // 静态凭证档不经令牌缓存：每次被拒都按预算重试一次。
                Ok(None) | Err(_) => budget.try_acquire(),
            }
        } else {
            false
        };
        let skip = if allowed {
            return None;
        } else if !self.options.auth_retry_enabled {
            RetrySkip::Disabled
        } else {
            self.observer.on_event(RuntimeEvent::BudgetExhausted {
                kind: RetryKind::Auth,
            });
            warn_budget_exhausted(&input.channel_id, RetryKind::Auth);
            RetrySkip::Budget
        };
        let outcome = match skip {
            RetrySkip::Disabled => RetryOutcome::SkippedDisabled,
            RetrySkip::Budget => RetryOutcome::SkippedBudget,
        };
        self.note_auth_retry(input, kind, outcome, Some(skip));
        Some(skip)
    }

    fn note_auth_retry(
        &self,
        input: &InvokeInput,
        kind: Option<AdapterKind>,
        result: RetryOutcome,
        skipped: Option<RetrySkip>,
    ) {
        if let Some(adapter) = kind {
            self.observer
                .on_event(RuntimeEvent::AuthRetry { adapter, result });
        }
        if skipped.is_none() {
            tracing::info!(
                target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
                event = "upstream.auth_retry",
                channel_id = %input.channel_id,
                adapter = %input.spec.adapter,
                result = result.label(),
                "upstream auth retry finished"
            );
        }
    }

    /// validate + ssrf syntax/literal stages; returns the resolved base URL.
    fn preflight(&self, input: &InvokeInput, trace: &mut Trace) -> Result<String, StageFail> {
        let span = tracing::info_span!(
            "egress_build",
            channel_id = %input.channel_id,
            adapter = %input.spec.adapter,
        );
        span.in_scope(|| self.preflight_inner(input, trace))
            .inspect_err(|fail| {
                mazbri_core::trace_spans::set_span_attr(&span, "error_stage", "egress_build");
                mazbri_core::trace_spans::set_span_attr(
                    &span,
                    "error_code",
                    fail.err.code().to_string(),
                );
                mazbri_core::trace_spans::set_span_error(&span, fail.err.to_string());
            })
    }

    fn preflight_inner(&self, input: &InvokeInput, trace: &mut Trace) -> Result<String, StageFail> {
        let v_start = Instant::now();
        let validate_fail = |err| StageFail::new("validate", v_start, err);
        if !input.spec_validated {
            mazbri_core::validate_egress_spec(&input.spec)
                .map_err(|e| validate_fail(ExecuteError::SpecInvalid(e.to_string())))?;
        }
        let payload_is_object = if let Some(ref raw) = input.raw_payload_json {
            let trimmed = raw.trim_ascii();
            trimmed.starts_with('{')
                && serde_json::from_str::<&serde_json::value::RawValue>(trimmed).is_ok()
        } else {
            input.payload.is_object()
        };
        if !payload_is_object {
            return Err(validate_fail(ExecuteError::SpecInvalid(
                "payload_json 必须是 JSON 对象".into(),
            )));
        }
        let base_url = input.spec.base_url.trim().to_string();
        let max_cap = input.options.max_body_capture_bytes;
        let mask = input.options.mask_secrets;
        trace.record(|| StageResult {
            name: "validate".into(),
            ok: true,
            latency_ms: elapsed_ms(v_start),
            request_summary: Some(StageSummary {
                method: Some(input.spec.request.method.clone()),
                url: Some(base_url.clone()),
                headers_masked: None,
                body_preview: Some(match input.raw_payload_json.as_deref() {
                    Some(raw) => redact_body_preview(raw, max_cap, mask),
                    None => redact_body_preview(&input.payload.to_string(), max_cap, mask),
                }),
                status: None,
                extracted: None,
                detail: Some(format!("adapter={}", input.spec.adapter)),
            }),
            response_summary: None,
            error: None,
        });

        let s_start = Instant::now();
        self.ssrf
            .validate_url_syntax_and_literal(&base_url)
            .map_err(|e| {
                StageFail::new("ssrf", s_start, ExecuteError::SsrfBlocked(e.to_string()))
            })?;
        if let Some(url) = ticket_token_url(input) {
            self.ssrf
                .validate_url_syntax_and_literal(url)
                .map_err(|e| {
                    StageFail::new(
                        "ssrf",
                        s_start,
                        ExecuteError::SsrfBlocked(format!("token_url: {e}")),
                    )
                })?;
        }
        trace.time("egress_build", v_start, true);
        trace.record(|| StageResult {
            name: "ssrf".into(),
            ok: true,
            latency_ms: elapsed_ms(s_start),
            request_summary: None,
            response_summary: None,
            error: None,
        });
        Ok(base_url)
    }

    /// 单渠道无副作用预热（严禁调用业务适配器）：
    /// 1. 校验 egress 规格与 `base_url` / `token_url` 字面 SSRF；
    /// 2. 经 `TokenCache` + `singleflight` 预热换票/JWT（对 `ws_unary` 提前续票以准备新 `PoolKey`）；
    /// 3. 对 `ws_unary` 渠道按真实 `PoolKey` 预热/保活 WebSocket 连接池。
    ///
    /// # Errors
    ///
    /// 规格非法、SSRF 阻断、换票失败或首探 WS 握手失败时返回 [`ExecuteError`]。
    pub async fn warm_channel(
        &self,
        config: Option<Arc<mazbri_core::SupplierConfig>>,
        spec: Arc<mazbri_core::ChannelEgressSpec>,
        credentials: &HashMap<String, String>,
        supplier_id: &str,
        channel_id: &str,
        ws_connections: usize,
    ) -> Result<ChannelWarmupOutcome, ExecuteError> {
        mazbri_core::validate_egress_spec(&spec)
            .map_err(|e| ExecuteError::SpecInvalid(e.to_string()))?;
        let base_url = spec.base_url.trim();
        self.ssrf
            .validate_url_syntax_and_literal(base_url)
            .map_err(|e| ExecuteError::SsrfBlocked(e.to_string()))?;
        if let Some(token_url) = ticket_token_url_for_spec(&spec) {
            self.ssrf
                .validate_url_syntax_and_literal(token_url)
                .map_err(|e| ExecuteError::SsrfBlocked(format!("token_url: {e}")))?;
        }

        let cache_key =
            effective_token_cache_key_parts(None, supplier_id, channel_id, &spec, credentials);
        let (auth_client, _adapter_client) =
            self.resolve_clients_for_spec(config.as_deref(), &spec)?;
        let is_ws = spec.adapter_kind() == Ok(mazbri_core::AdapterKind::WsUnary);
        let applied = apply_auth(crate::auth::AuthApply {
            client: &auth_client,
            ssrf: &self.ssrf,
            token_cache: &self.token_cache,
            spec: &spec,
            base_url,
            credentials,
            cache_key: &cache_key,
            token_default_ttl: self.options.token_default_ttl,
            request_id: "",
            wire_clock: None,
            preempt_refresh_lead: if is_ws {
                WS_WARMUP_TOKEN_PREEMPT_LEAD
            } else {
                Duration::ZERO
            },
        })
        .await?;

        let mut outcome = ChannelWarmupOutcome {
            token_warmed: applied.token.is_some(),
            ws_connections_warmed: 0,
        };
        if is_ws {
            let target = crate::adapters::ws_unary::build_ws_handshake_target(
                base_url,
                &spec,
                config.as_deref(),
                &applied,
                &self.ssrf,
            )?;
            let default_ws = self.ws_pool.config().max_idle_per_key.clamp(1, 32) as usize;
            let desired = if ws_connections > 0 {
                ws_connections
            } else {
                default_ws
            };
            outcome.ws_connections_warmed = self
                .ws_pool
                .warm_connections(
                    target.key,
                    &target.url,
                    &target.header_pairs,
                    &self.ssrf,
                    target.tls,
                    desired,
                )
                .await?;
        }
        Ok(outcome)
    }

    fn resolve_clients_for_spec(
        &self,
        config: Option<&mazbri_core::SupplierConfig>,
        spec: &mazbri_core::ChannelEgressSpec,
    ) -> Result<(Arc<reqwest::Client>, Arc<reqwest::Client>), ExecuteError> {
        let supplier_tls = config
            .and_then(|c| c.tls.as_ref())
            .filter(|t| !t.is_empty());
        let endpoint_tls = spec.tls.as_ref().filter(|t| !t.is_empty());
        let effective_tls = endpoint_tls.or(supplier_tls);
        let endpoint_declares_ticket = spec.auth.as_ref().is_some_and(|a| {
            a.token_url.as_deref().is_some_and(|s| !s.trim().is_empty())
                || a.token_path
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        });
        let auth_tls = if endpoint_declares_ticket {
            effective_tls
        } else {
            supplier_tls.or(endpoint_tls)
        };
        let auth_client = self.resolve_http_client(auth_tls)?;
        let adapter_client = self.resolve_http_client(effective_tls)?;
        Ok((auth_client, adapter_client))
    }

    fn resolve_attempt_clients(
        &self,
        input: &InvokeInput,
    ) -> Result<(Arc<reqwest::Client>, Arc<reqwest::Client>), ExecuteError> {
        self.resolve_clients_for_spec(input.config.as_deref(), &input.spec)
    }

    async fn run_auth_stage(
        &self,
        input: &InvokeInput,
        base_url: &str,
        cache_key: &str,
        trace: &mut Trace,
    ) -> Result<(Arc<reqwest::Client>, AppliedAuth), StageFail> {
        let a_start = Instant::now();
        let auth_span = if trace.retry_round {
            tracing::info_span!(
                "upstream_auth#retry",
                channel_id = %input.channel_id,
                adapter = %input.spec.adapter,
                retry = true,
            )
        } else {
            tracing::info_span!(
                "upstream_auth",
                channel_id = %input.channel_id,
                adapter = %input.spec.adapter,
            )
        };
        let res: Result<(Arc<reqwest::Client>, AppliedAuth), StageFail> = async {
            let (auth_client, adapter_client) = self
                .resolve_attempt_clients(input)
                .map_err(|e| StageFail::new("auth", a_start, e))?;
            let applied = apply_auth(crate::auth::AuthApply {
                client: &auth_client,
                ssrf: &self.ssrf,
                token_cache: &self.token_cache,
                spec: &input.spec,
                base_url,
                credentials: &input.credentials,
                cache_key,
                token_default_ttl: self.options.token_default_ttl,
                request_id: &input.request_id,
                wire_clock: Some(&trace.wire_clock),
                preempt_refresh_lead: Duration::ZERO,
            })
            .await
            .map_err(|e| StageFail::new("auth", a_start, e))?;
            Ok((adapter_client, applied))
        }
        .instrument(auth_span.clone())
        .await;
        match res {
            Ok((adapter_client, applied)) => {
                trace.time("upstream_auth", a_start, true);
                trace.record(|| auth_stage(input, &applied, a_start));
                drop(auth_span);
                Ok((adapter_client, applied))
            }
            Err(fail) => {
                mazbri_core::trace_spans::set_span_error(&auth_span, fail.err.to_string());
                drop(auth_span);
                Err(fail)
            }
        }
    }

    /// One auth + adapter round（重试轮前被拒令牌已由 [`Self::auth_retry_gate`] 作废）。
    async fn attempt(
        &self,
        input: &InvokeInput,
        base_url: &str,
        cache_key: &str,
        trace: &mut Trace,
        retry_log: &RetryLog,
    ) -> AttemptOutcome {
        let (adapter_client, applied) =
            match self.run_auth_stage(input, base_url, cache_key, trace).await {
                Ok(pair) => pair,
                Err(fail) => return AttemptOutcome::Failed(fail),
            };
        let kind = match input.spec.adapter_kind() {
            Ok(k) => k,
            Err(e) => {
                return AttemptOutcome::Failed(StageFail::new(
                    "adapter",
                    Instant::now(),
                    ExecuteError::SpecInvalid(e.to_string()),
                ));
            }
        };
        let auth_only = matches!(input.mode, ExecuteMode::AuthOnly);
        if auth_only && matches!(kind, AdapterKind::Grpc | AdapterKind::WsUnary) {
            return AttemptOutcome::done(trace.result(ResultParts {
                token: applied.token,
                ..ResultParts::ok()
            }));
        }
        let u_start = Instant::now();
        let wire_span = build_wire_span(input, trace.retry_round);
        let derived_keys;
        let pipeline_keys_ref: &crate::crypto_pipeline::PipelineKeys =
            if let Some(ref prebuilt) = input.pipeline_keys {
                prebuilt.as_ref()
            } else {
                derived_keys = pipeline_keys_from_credentials(&input.credentials);
                &derived_keys
            };
        let registry = AlgorithmRegistry::global();
        let invalidation = effective_invalidation(input);
        let stale_budget = self.retry_budgets.for_key(cache_key);
        let ctx = AdapterCtx {
            client: &adapter_client,
            h2c_client: &self.h2c_client,
            ssrf: &self.ssrf,
            input,
            base_url,
            auth: &applied,
            timeout: input.timeout,
            ws_pool: &self.ws_pool,
            pipeline_keys: pipeline_keys_ref,
            registry,
            invalidation: &invalidation,
            ws_stale_retry: self
                .options
                .ws_stale_retry_enabled
                .then_some(&*stale_budget),
            observer: &*self.observer,
            retry_log,
            wire_clock: &trace.wire_clock,
        };
        let _grpc_permit = if kind == AdapterKind::Grpc {
            match tokio::time::timeout(input.timeout, self.grpc_semaphore.clone().acquire_owned())
                .await
            {
                Ok(Ok(permit)) => Some(permit),
                Ok(Err(_)) => {
                    let e = ExecuteError::UpstreamTransport(
                        "outbound gRPC concurrency semaphore closed".into(),
                    );
                    mazbri_core::trace_spans::set_span_error(&wire_span, e.to_string());
                    drop(wire_span);
                    return AttemptOutcome::Failed(StageFail::new("upstream", u_start, e));
                }
                Err(_) => {
                    let e = ExecuteError::UpstreamTransport(format!(
                        "outbound gRPC concurrency limit ({}) wait timed out",
                        self.options.grpc_max_concurrency
                    ));
                    mazbri_core::trace_spans::set_span_error(&wire_span, e.to_string());
                    drop(wire_span);
                    return AttemptOutcome::Failed(StageFail::new("upstream", u_start, e));
                }
            }
        } else {
            None
        };
        let outcome = match invoke_adapter(&ctx, kind)
            .instrument(wire_span.clone())
            .await
        {
            Ok(o) => o,
            Err(e) => {
                mazbri_core::trace_spans::set_span_error(&wire_span, e.to_string());
                drop(wire_span);
                return AttemptOutcome::Failed(StageFail::new("upstream", u_start, e));
            }
        };
        finish_wire_span(&wire_span, &outcome, auth_only);
        drop(wire_span);
        finalize_adapter_outcome(input, applied, outcome, auth_only, u_start, trace)
    }
}

fn build_wire_span(input: &InvokeInput, retry_round: bool) -> tracing::Span {
    if retry_round {
        tracing::info_span!(
            "upstream_wire#retry",
            otel.kind = "client",
            channel_id = %input.channel_id,
            adapter = %input.spec.adapter,
            retry = true,
        )
    } else {
        tracing::info_span!(
            "upstream_wire",
            otel.kind = "client",
            channel_id = %input.channel_id,
            adapter = %input.spec.adapter,
        )
    }
}

fn finish_wire_span(wire_span: &tracing::Span, outcome: &AdapterOutcome, auth_only: bool) {
    mazbri_core::trace_spans::set_span_attr(
        wire_span,
        "http.status_code",
        i64::from(outcome.response.status),
    );
    let wire_us = mazbri_core::num::micros_u64(outcome.response.wire_duration);
    mazbri_core::trace_spans::set_span_attr(
        wire_span,
        "upstream_wire_us",
        i64::try_from(wire_us).unwrap_or(i64::MAX),
    );
    if !auth_only && (outcome.biz_error.is_some() || !(200..300).contains(&outcome.response.status))
    {
        let msg = outcome.biz_error.as_ref().map_or_else(
            || format!("HTTP {}", outcome.response.status),
            |b| b.message.clone(),
        );
        mazbri_core::trace_spans::set_span_error(wire_span, msg);
    }
}

fn finalize_adapter_outcome(
    input: &InvokeInput,
    applied: AppliedAuth,
    outcome: AdapterOutcome,
    auth_only: bool,
    u_start: Instant,
    trace: &mut Trace,
) -> AttemptOutcome {
    if auth_only {
        let meta = trace.upstream_meta(&outcome.response);
        return AttemptOutcome::done(trace.result(ResultParts {
            upstream_meta: Some(meta),
            token: applied.token,
            response: Some(outcome.response),
            ..ResultParts::ok()
        }));
    }
    trace.time(
        "upstream_wire",
        u_start,
        outcome.biz_error.is_none() && (200..300).contains(&outcome.response.status),
    );
    trace.record(|| upstream_stage(input, &applied, &outcome, u_start));
    let rejection = outcome.auth_rejection;
    let meta = trace.upstream_meta(&outcome.response);
    let latency_ms = meta.latency_ms;
    let payload = if outcome.raw_payload_json.is_some() {
        None
    } else {
        Some(outcome.payload)
    };
    let mut result = trace.result(ResultParts {
        ok: outcome.biz_error.is_none(),
        payload,
        raw_payload_json: outcome.raw_payload_json,
        biz_error: outcome.biz_error,
        upstream_meta: Some(meta),
        token: applied.token,
        response: Some(outcome.response),
        ..ResultParts::ok()
    });
    result.latency_ms = latency_ms;
    match rejection {
        Some(rejection) => AttemptOutcome::AuthRejected(rejection, Box::new(result)),
        None => AttemptOutcome::done(result),
    }
}

/// `token_url` of a ticket-style auth profile (must pass SSRF too).
fn ticket_token_url_for_spec(spec: &mazbri_core::ChannelEgressSpec) -> Option<&str> {
    let auth = spec.auth.as_ref()?;
    if !auth
        .profile_kind()
        .is_ok_and(mazbri_core::AuthProfile::uses_ticket)
    {
        return None;
    }
    auth.token_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn ticket_token_url(input: &InvokeInput) -> Option<&str> {
    ticket_token_url_for_spec(&input.spec)
}

/// `TransformPreview`: render the adapter wrap, no network.
fn transform_preview(input: &InvokeInput, base_url: String, mut trace: Trace) -> InvokeResult {
    let max_cap = input.options.max_body_capture_bytes;
    let mask = input.options.mask_secrets;
    if input.spec.request.body_encoding == mazbri_core::BodyEncoding::Multipart {
        return transform_preview_multipart(input, base_url, trace, max_cap, mask);
    }
    let (preview, wrap_err) = match crate::adapters::wrap_by_name(&input.spec, &input.payload) {
        Ok(v) => (v, None),
        Err(e) => (input.payload.clone(), Some(e)),
    };
    trace.record(|| StageResult {
        name: "request_transform".into(),
        ok: wrap_err.is_none(),
        latency_ms: 0,
        request_summary: Some(StageSummary {
            method: Some(input.spec.request.method.clone()),
            url: Some(base_url),
            headers_masked: None,
            body_preview: Some(redact_body_preview(&preview.to_string(), max_cap, mask)),
            status: None,
            extracted: None,
            detail: Some("transform_preview (no network)".into()),
        }),
        response_summary: None,
        error: wrap_err.as_ref().map(ToString::to_string),
    });
    trace.result(ResultParts {
        ok: wrap_err.is_none(),
        payload: Some(preview),
        error_code: wrap_err.as_ref().map(|e| e.code().to_string()),
        error_message: wrap_err.map(|e| e.to_string()),
        ..ResultParts::ok()
    })
}

fn transform_preview_multipart(
    input: &InvokeInput,
    base_url: String,
    mut trace: Trace,
    max_cap: usize,
    mask: bool,
) -> InvokeResult {
    match crate::adapters::multipart::assemble_multipart(&input.spec, &input.payload) {
        Ok(Ok(assembled)) => {
            let preview_json = serde_json::json!({
                "encoding": "multipart",
                "total_wire_bytes": assembled.body.len(),
                "parts": assembled.parts_preview,
            });
            let headers = HashMap::from([("Content-Type".into(), assembled.content_type)]);
            trace.record(|| StageResult {
                name: "request_transform".into(),
                ok: true,
                latency_ms: 0,
                request_summary: Some(StageSummary {
                    method: Some(input.spec.request.method.clone()),
                    url: Some(base_url),
                    headers_masked: Some(headers),
                    body_preview: Some(redact_body_preview(
                        &preview_json.to_string(),
                        max_cap,
                        mask,
                    )),
                    status: None,
                    extracted: None,
                    detail: Some("transform_preview (no network)".into()),
                }),
                response_summary: None,
                error: None,
            });
            trace.result(ResultParts {
                ok: true,
                payload: Some(preview_json),
                ..ResultParts::ok()
            })
        }
        Ok(Err(client_err)) => {
            let code = client_err.code.to_string();
            let msg = client_err.message;
            trace.record(|| StageResult {
                name: "request_transform".into(),
                ok: false,
                latency_ms: 0,
                request_summary: Some(StageSummary {
                    method: Some(input.spec.request.method.clone()),
                    url: Some(base_url),
                    headers_masked: None,
                    body_preview: None,
                    status: None,
                    extracted: None,
                    detail: Some("transform_preview (no network)".into()),
                }),
                response_summary: None,
                error: Some(msg.clone()),
            });
            trace.result(ResultParts {
                ok: false,
                payload: None,
                error_code: Some(code),
                error_message: Some(msg),
                ..ResultParts::ok()
            })
        }
        Err(exec_err) => {
            let code = exec_err.code().to_string();
            let msg = exec_err.to_string();
            trace.record(|| StageResult {
                name: "request_transform".into(),
                ok: false,
                latency_ms: 0,
                request_summary: Some(StageSummary {
                    method: Some(input.spec.request.method.clone()),
                    url: Some(base_url),
                    headers_masked: None,
                    body_preview: None,
                    status: None,
                    extracted: None,
                    detail: Some("transform_preview (no network)".into()),
                }),
                response_summary: None,
                error: Some(msg.clone()),
            });
            trace.result(ResultParts {
                ok: false,
                payload: None,
                error_code: Some(code),
                error_message: Some(msg),
                ..ResultParts::ok()
            })
        }
    }
}

fn auth_stage(input: &InvokeInput, applied: &AppliedAuth, started: Instant) -> StageResult {
    StageResult {
        name: "auth".into(),
        ok: true,
        latency_ms: elapsed_ms(started),
        request_summary: Some(StageSummary {
            method: None,
            url: None,
            headers_masked: Some(mask_headers(&applied.headers, input.options.mask_secrets)),
            body_preview: None,
            status: None,
            extracted: Some(serde_json::json!({
                "token_present": applied.token.is_some()
            })),
            detail: input.spec.auth.as_ref().map(|a| a.profile.clone()),
        }),
        response_summary: None,
        error: None,
    }
}

fn upstream_stage(
    input: &InvokeInput,
    applied: &AppliedAuth,
    outcome: &AdapterOutcome,
    started: Instant,
) -> StageResult {
    let mask = input.options.mask_secrets;
    let response = &outcome.response;
    StageResult {
        name: "upstream".into(),
        ok: outcome.biz_error.is_none() && (200..300).contains(&response.status),
        latency_ms: elapsed_ms(started),
        request_summary: Some(StageSummary {
            method: Some(response.method.clone()),
            url: Some(response.final_url.clone()),
            headers_masked: Some(mask_headers(
                &merge_request_headers(applied, &input.spec),
                mask,
            )),
            body_preview: None,
            status: None,
            extracted: None,
            detail: None,
        }),
        response_summary: Some(StageSummary {
            method: None,
            url: None,
            headers_masked: Some(mask_headers(&response.headers, mask)),
            body_preview: Some(redact_body_preview(
                &String::from_utf8_lossy(&response.body),
                input.options.max_body_capture_bytes,
                mask,
            )),
            status: Some(response.status),
            extracted: Some(outcome.payload.clone()),
            detail: None,
        }),
        error: outcome.biz_error.as_ref().map(|b| b.message.clone()),
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::saturating_from(since.elapsed().as_millis())
}

/// A failed stage: name, when it started, and the error.
struct StageFail {
    stage: &'static str,
    started: Instant,
    err: ExecuteError,
}

impl StageFail {
    fn new(stage: &'static str, started: Instant, err: ExecuteError) -> Self {
        Self {
            stage,
            started,
            err,
        }
    }
}

/// Result of one auth + adapter round.
enum AttemptOutcome {
    Done(Box<InvokeResult>),
    Failed(StageFail),
    /// 上游按认证失效规则拒绝了本轮令牌；附带本轮的真实结果，供不重试时原样返回。
    AuthRejected(AuthRejection, Box<InvokeResult>),
}

impl AttemptOutcome {
    fn done(result: InvokeResult) -> Self {
        Self::Done(Box::new(result))
    }
}

/// Non-stage fields of an [`InvokeResult`].
struct ResultParts {
    ok: bool,
    payload: Option<serde_json::Value>,
    raw_payload_json: Option<String>,
    biz_error: Option<crate::types::BizError>,
    error_code: Option<String>,
    error_message: Option<String>,
    upstream_meta: Option<UpstreamMeta>,
    token: Option<String>,
    response: Option<crate::types::OutboundResponse>,
}

impl ResultParts {
    fn ok() -> Self {
        Self {
            ok: true,
            payload: None,
            raw_payload_json: None,
            biz_error: None,
            error_code: None,
            error_message: None,
            upstream_meta: None,
            token: None,
            response: None,
        }
    }
}

/// Stage collector for one invoke: records only when tracing is on.
struct Trace {
    start: Instant,
    wire_clock: WireClock,
    stages: Vec<StageResult>,
    enabled: bool,
    adapter: String,
    /// 认证重试轮：阶段名加 `#retry` 后缀。
    retry_round: bool,
    /// 上游流水号响应头（egress spec `response.request_id_header`，缺省 `x-request-id`）。
    request_id_header: String,
    /// 轻量阶段耗时，总是采集（bypass 阶段日志）。
    timings: Vec<StageTiming>,
}

impl Trace {
    fn new(input: &InvokeInput) -> Self {
        Self {
            start: Instant::now(),
            wire_clock: WireClock::new(),
            stages: Vec::new(),
            enabled: input.options.collect_trace || !matches!(input.mode, ExecuteMode::Production),
            adapter: input.spec.adapter.clone(),
            retry_round: false,
            request_id_header: input.spec.upstream_request_id_header().to_string(),
            timings: Vec::new(),
        }
    }

    /// 记一个轻量阶段耗时（不受 `enabled` 影响）；认证重试轮加 `#retry` 后缀。
    fn time(&mut self, name: &str, started: Instant, ok: bool) {
        let name = if self.retry_round {
            format!("{name}#retry")
        } else {
            name.to_string()
        };
        self.timings.push(StageTiming {
            name,
            us: mazbri_core::num::micros_u64(started.elapsed()),
            ok,
        });
    }

    fn record(&mut self, stage: impl FnOnce() -> StageResult) {
        if self.enabled {
            let mut stage = stage();
            if self.retry_round {
                stage.name.push_str("#retry");
            }
            self.stages.push(stage);
        }
    }

    fn upstream_meta(&self, response: &crate::types::OutboundResponse) -> UpstreamMeta {
        let request_id = response
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&self.request_id_header))
            .map_or_default(|(_, v)| v.trim().to_string());
        let total_wire = self.wire_clock.total();
        let effective_wire = if total_wire.is_zero() {
            response.wire_duration
        } else {
            total_wire
        };
        UpstreamMeta {
            status: response.status,
            url: response.final_url.clone(),
            adapter: self.adapter.clone(),
            latency_ms: mazbri_core::num::millis_u64(effective_wire),
            latency_us: mazbri_core::num::micros_u64(effective_wire),
            method: response.method.clone(),
            path: response.path.clone(),
            protocol: response.protocol.clone(),
            request_id,
        }
    }

    fn result(&mut self, parts: ResultParts) -> InvokeResult {
        InvokeResult {
            ok: parts.ok,
            latency_ms: elapsed_ms(self.start),
            stages: std::mem::take(&mut self.stages),
            payload: parts.payload,
            raw_payload_json: parts.raw_payload_json,
            biz_error: parts.biz_error,
            error_code: parts.error_code,
            error_message: parts.error_message,
            upstream_meta: parts.upstream_meta,
            token: parts.token,
            response: parts.response,
            internal_retries: 0,
            retry_reasons: Vec::new(),
            retry_skipped: None,
            stage_timings: std::mem::take(&mut self.timings),
        }
    }

    fn fail(mut self, fail: StageFail) -> InvokeResult {
        let StageFail {
            stage,
            started,
            err,
        } = fail;
        let timing_name = match stage {
            "validate" | "ssrf" => "egress_build",
            "auth" => "upstream_auth",
            _ => "upstream_wire",
        };
        self.time(timing_name, started, false);
        self.record(|| StageResult {
            name: stage.into(),
            ok: false,
            latency_ms: elapsed_ms(started),
            request_summary: None,
            response_summary: None,
            error: Some(err.to_string()),
        });
        let total_wire = self.wire_clock.total();
        let upstream_meta = Some(UpstreamMeta {
            adapter: self.adapter.clone(),
            latency_ms: mazbri_core::num::millis_u64(total_wire),
            latency_us: mazbri_core::num::micros_u64(total_wire),
            ..Default::default()
        });
        self.result(ResultParts {
            ok: false,
            error_code: Some(err.code().to_string()),
            error_message: Some(err.to_string()),
            upstream_meta,
            ..ResultParts::ok()
        })
    }

    /// 认证被拒的最终结果（重试后仍被拒，或跳过重试）：保留最后一轮的上游元信息与阶段，
    /// 结果标记为 `UPSTREAM_AUTH_REJECTED`。
    fn auth_rejected(&self, message: String, mut last: InvokeResult) -> InvokeResult {
        let err = ExecuteError::UpstreamAuthRejected(message);
        let total_wire = self.wire_clock.total();
        if let Some(ref mut meta) = last.upstream_meta
            && !total_wire.is_zero()
        {
            meta.latency_ms = mazbri_core::num::millis_u64(total_wire);
            meta.latency_us = mazbri_core::num::micros_u64(total_wire);
        }
        InvokeResult {
            ok: false,
            latency_ms: mazbri_core::num::millis_u64(total_wire),
            payload: None,
            raw_payload_json: None,
            biz_error: None,
            error_code: Some(err.code().to_string()),
            error_message: Some(err.to_string()),
            ..last
        }
    }
}

/// Resolve timeout: explicit override, else `config.total_ms`, else 15s.
#[must_use]
pub fn resolve_timeout(override_secs: u64, config_total_ms: Option<u64>) -> Duration {
    if override_secs > 0 {
        Duration::from_secs(override_secs)
    } else if let Some(ms) = config_total_ms {
        Duration::from_millis(ms.max(1))
    } else {
        Duration::from_secs(15)
    }
}

#[cfg(test)]
mod options_tests {
    use super::*;

    #[test]
    fn default_options_are_valid() {
        assert!(RuntimeOptions::default().validate().is_ok());
    }

    #[test]
    fn invalid_options_rejected() {
        let cases: [fn(&mut RuntimeOptions); 8] = [
            |o| o.retry_budget_ratio = 0.0,
            |o| o.retry_budget_ratio = 1.5,
            |o| o.retry_budget_ratio = f64::NAN,
            |o| o.token_refresh_skew = o.token_default_ttl,
            |o| o.token_default_ttl = Duration::ZERO,
            |o| o.retry_budget_window = Duration::ZERO,
            |o| o.ws_max_concurrent = 0,
            |o| o.ws_pool_idle_ttl = Duration::ZERO,
        ];
        for (i, mutate) in cases.iter().enumerate() {
            let mut o = RuntimeOptions::default();
            mutate(&mut o);
            assert!(o.validate().is_err(), "case {i}");
        }
    }

    #[test]
    fn with_options_rebuilds_ws_pool() {
        let client = Arc::new(reqwest::Client::new());
        let opts = RuntimeOptions {
            ws_max_concurrent: 3,
            ws_pool_idle_ttl: Duration::from_secs(7),
            ..RuntimeOptions::default()
        };
        let engine = RuntimeEngine::new(
            client,
            SsrfChecker::with_allow_private_and_loopback(true, true),
        )
        .with_options(opts.clone());
        assert_eq!(engine.options(), &opts);
        assert_eq!(engine.ws_pool().config().max_concurrent, 3);
        assert_eq!(engine.ws_pool().config().idle_ttl, Duration::from_secs(7));
    }

    #[test]
    fn tls_client_cache_reuses_identical_fingerprint_and_rejects_bad_pem() {
        let base = Arc::new(reqwest::Client::new());
        let engine = RuntimeEngine::new(
            base.clone(),
            SsrfChecker::with_allow_private_and_loopback(true, true),
        )
        .with_http_client_defaults(
            HttpClientDefaults::new("reqwest", Duration::from_secs(3), Duration::from_secs(10))
                .with_pool_max_idle_per_host(256)
                .with_pool_idle_timeout(Duration::from_secs(120))
                .with_max_concurrent_connects(Some(64)),
        );

        assert_eq!(engine.http_client_defaults().pool_max_idle_per_host, 256);
        assert_eq!(
            engine.http_client_defaults().pool_idle_timeout,
            Duration::from_secs(120)
        );
        assert_eq!(
            engine.http_client_defaults().max_concurrent_connects(),
            Some(64)
        );

        let default_resolved = engine.resolve_http_client(None).unwrap();
        assert!(Arc::ptr_eq(&default_resolved, &base));

        let skip_tls = UpstreamTlsSpec {
            insecure_skip_verify: true,
            ..UpstreamTlsSpec::default()
        };
        let c1 = engine.resolve_http_client(Some(&skip_tls)).unwrap();
        let c2 = engine.resolve_http_client(Some(&skip_tls)).unwrap();
        assert!(!Arc::ptr_eq(&c1, &base));
        assert!(Arc::ptr_eq(&c1, &c2));

        let bad_ca = UpstreamTlsSpec {
            insecure_skip_verify: false,
            ca_cert: Some(
                "-----BEGIN CERTIFICATE-----\nNOT_BASE64\n-----END CERTIFICATE-----".into(),
            ),
            ..UpstreamTlsSpec::default()
        };
        assert!(engine.resolve_http_client(Some(&bad_ca)).is_err());
    }

    #[tokio::test]
    async fn warm_http_target_maintains_http1_pool_and_skips_connection_close() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let force_close = Arc::new(AtomicBool::new(false));
        let accepted_srv = Arc::clone(&accepted);
        let close_srv = Arc::clone(&force_close);

        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let close_flag = Arc::clone(&close_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if close_flag.load(Ordering::Relaxed) {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 9\r\n\r\nnot found",
                                )
                                .await;
                            break;
                        }
                        if stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found",
                            )
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let defaults =
            HttpClientDefaults::new("reqwest", Duration::from_secs(2), Duration::from_secs(2))
                .with_pool_max_idle_per_host(64)
                .with_pool_idle_timeout(Duration::from_secs(30))
                .with_max_concurrent_connects(Some(32));
        let client = Arc::new(defaults.build_client(&ssrf).unwrap());
        let engine = RuntimeEngine::new(client, ssrf).with_http_client_defaults(defaults);
        let url = format!("http://{addr}/health");

        let spec = WarmTargetSpec {
            url: &url,
            method: "GET",
            connections: 8,
            h2c: false,
            tls: None,
            probe_timeout: Duration::from_secs(2),
        };
        let pooled1 = engine.warm_http_target(spec).await.unwrap();
        assert_eq!(pooled1, 8);
        assert_eq!(accepted.load(Ordering::Relaxed), 8);

        // Second cycle reuses all 8 warm connections without opening extra sockets.
        let pooled2 = engine.warm_http_target(spec).await.unwrap();
        assert_eq!(pooled2, 8);
        assert_eq!(accepted.load(Ordering::Relaxed), 8);

        // Side-effect methods are rejected.
        let bad_method = WarmTargetSpec {
            method: "POST",
            ..spec
        };
        assert!(engine.warm_http_target(bad_method).await.is_err());

        // Connection: close responses return 0 pooled count.
        force_close.store(true, Ordering::Relaxed);
        let closed = engine
            .warm_http_target(WarmTargetSpec {
                connections: 1,
                ..spec
            })
            .await
            .unwrap();
        assert_eq!(closed, 0);

        srv.abort();
    }

    #[tokio::test]
    async fn warm_http_target_first_probe_short_circuits_on_failure_and_connection_close() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let drop_without_response = Arc::new(AtomicBool::new(false));
        let accepted_srv = Arc::clone(&accepted);
        let drop_srv = Arc::clone(&drop_without_response);

        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let should_drop = drop_srv.load(Ordering::Relaxed);
                tokio::spawn(async move {
                    if should_drop {
                        drop(stream);
                        return;
                    }
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf).await
                        && n > 0
                    {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                            )
                            .await;
                    }
                });
            }
        });

        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let defaults =
            HttpClientDefaults::new("reqwest", Duration::from_secs(2), Duration::from_secs(2))
                .with_pool_max_idle_per_host(64)
                .with_pool_idle_timeout(Duration::from_secs(30));
        let client = Arc::new(defaults.build_client(&ssrf).unwrap());
        let engine = RuntimeEngine::new(client, ssrf).with_http_client_defaults(defaults);
        let url = format!("http://{addr}/health");
        let spec = WarmTargetSpec {
            url: &url,
            method: "GET",
            connections: 8,
            h2c: false,
            tls: None,
            probe_timeout: Duration::from_secs(2),
        };

        // Connection: close must stop after the single first probe even when desired > 1.
        let pooled = engine.warm_http_target(spec).await.unwrap();
        assert_eq!(pooled, 0);
        assert_eq!(accepted.load(Ordering::Relaxed), 1);

        // First-probe transport failure must also stop after a single connection attempt.
        accepted.store(0, Ordering::Relaxed);
        drop_without_response.store(true, Ordering::Relaxed);
        assert!(engine.warm_http_target(spec).await.is_err());
        assert_eq!(accepted.load(Ordering::Relaxed), 1);

        srv.abort();
    }

    #[tokio::test]
    async fn global_connect_limiter_caps_in_flight_handshakes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Hold accepted sockets briefly before TLS handshake completes so connect stays in-flight.
        let active_handshakes = Arc::new(AtomicUsize::new(0));
        let peak_handshakes = Arc::new(AtomicUsize::new(0));
        let active_srv = Arc::clone(&active_handshakes);
        let peak_srv = Arc::clone(&peak_handshakes);

        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let active = Arc::clone(&active_srv);
                let peak = Arc::clone(&peak_srv);
                tokio::spawn(async move {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                });
            }
        });

        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let defaults =
            HttpClientDefaults::new("reqwest", Duration::from_secs(2), Duration::from_secs(2))
                .with_max_concurrent_connects(Some(3));
        let client = Arc::new(defaults.build_client(&ssrf).unwrap());
        let url = format!("https://{addr}/health");

        let _ = futures_util::future::join_all((0..12).map(|_| client.get(&url).send())).await;
        let observed_peak = peak_handshakes.load(Ordering::SeqCst);
        assert!(
            (1..=3).contains(&observed_peak),
            "expected peak concurrent handshakes in 1..=3, got {observed_peak}"
        );
        srv.abort();
    }
}
