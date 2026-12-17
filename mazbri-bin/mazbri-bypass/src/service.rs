//! Bypass HTTP proxy service — production path uses shared `mazbri-upstream-runtime`.

use crate::metrics::UpstreamMetricsRecorder;
use futures::StreamExt;
use mazbri_core::net::ssrf::SsrfChecker;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::trace_propagation::{remote_span_context, set_remote_parent};
use mazbri_core::{
    AccessHttpFields, AccessLogEvent, AccessNetworkFields, AccessOutcomeFields, AccessRouteFields,
    AccessTimingFields, AccessUpstreamMetaFields, ChannelEgressSpec, SECRET_OWNER_KIND_CHANNEL,
    SECRET_OWNER_KIND_SUPPLIER, SupplierConfig, TraceContext, classify_outcome, emit_access_log,
    hash_egress_spec_json, normalize_upstream_host, parse_and_validate_egress, request_id_or_new,
};
use mazbri_upstream_contracts::UPSTREAM_AUTH_REJECTED_PREFIX;
use mazbri_upstream_contracts::mgmt_probe::{ProbeInvokeRequest, ProbeInvokeResponse};
use mazbri_upstream_contracts::shared as upstream_proto;
use mazbri_upstream_runtime::{
    DescriptorPool, ExecuteMode, ExecuteOptions, HttpClientDefaults, InvokeInput, PipelineKeys,
    RuntimeEngine, RuntimeOptions, StageResult, decode_grpc_descriptor_pool,
    pipeline_keys_from_credentials,
};
use moka::future::Cache as FutureCache;
use moka::sync::Cache;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tonic::{Request, Response};
use tracing::Instrument;
use uuid::Uuid;

const ACCESS_LOG_QUEUE_CAPACITY: usize = 16_384;
static PENDING_BYPASS_LOGS: AtomicUsize = AtomicUsize::new(0);
static LOG_DRAIN_NOTIFY: Notify = Notify::const_new();

fn spawn_bypass_log_worker() -> Option<mpsc::Sender<BypassLogSnapshot>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let (tx, mut rx) = mpsc::channel::<BypassLogSnapshot>(ACCESS_LOG_QUEUE_CAPACITY);
    handle.spawn(async move {
        while let Some(snapshot) = rx.recv().await {
            snapshot.emit();
            if PENDING_BYPASS_LOGS.fetch_sub(1, Ordering::AcqRel) == 1 {
                LOG_DRAIN_NOTIFY.notify_waiters();
            }
        }
    });
    Some(tx)
}

pub async fn drain_pending_logs(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let notified = LOG_DRAIN_NOTIFY.notified();
        if PENDING_BYPASS_LOGS.load(Ordering::Acquire) == 0 {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let _ = tokio::time::timeout(deadline.saturating_duration_since(now), notified).await;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(
            remaining,
            tokio::task::spawn_blocking(mazbri_core::flush_access_logs),
        )
        .await;
    }
}

fn hash_config_json(config_json: &str) -> String {
    let digest = Sha256::digest(config_json.as_bytes());
    hex::encode(digest)
}

#[derive(Clone)]
struct CachedSupplierConfig {
    hash: String,
    config: Arc<SupplierConfig>,
    credentials: HashMap<String, String>,
    pipeline_keys: Arc<PipelineKeys>,
}

#[derive(Clone)]
struct CachedEgressSpec {
    hash: String,
    spec: Arc<ChannelEgressSpec>,
}

#[derive(Clone)]
struct CachedArtifact {
    bytes: Arc<[u8]>,
    descriptor_pool: Option<Arc<DescriptorPool>>,
}

#[derive(Clone)]
pub struct MazbriBypassServiceImpl {
    engine: RuntimeEngine,
    service_name: Arc<str>,
    instance_id: Arc<str>,
    db: Arc<PgPool>,
    supplier_config_cache: Cache<String, CachedSupplierConfig>,
    egress_spec_cache: Cache<String, CachedEgressSpec>,
    artifact_cache: FutureCache<String, CachedArtifact>,
    /// 出站 HTTP 客户端的 User-Agent（`upstream.user_agent`），记入访问日志。
    user_agent: Arc<str>,
    log_tx: Option<mpsc::Sender<BypassLogSnapshot>>,
}

/// bypass 侧配置缓存的空闲过期时间：命中即续期。网关只在首次或收到 `CONFIG_CACHE_MISS`
/// 后才发全量配置，按写入时间过期会让每个活跃渠道周期性地多一次未命中重发。
const CONFIG_CACHE_IDLE: Duration = Duration::from_secs(600);
/// `upstream_artifacts` 按 UUID 不可变：采用命中续期（空闲 1 小时回收）+ 字节权重上限，
/// 避免活跃 gRPC 通道周期性硬过期回源查库，同时防止大制品按条目计数撑爆内存。
const ARTIFACT_CACHE_IDLE: Duration = Duration::from_secs(3_600);
const ARTIFACT_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ARTIFACT_WARMUP_MAX_ROWS: i64 = 256;
const ARTIFACT_WARMUP_MAX_ITEM_BYTES: i64 = 4 * 1024 * 1024;
const ARTIFACT_WARMUP_BUDGET_BYTES: u64 = ARTIFACT_CACHE_MAX_BYTES * 3 / 4;
const ARTIFACT_WARMUP_DECODE_CONCURRENCY: usize = 4;
const WARMUP_CHANNEL_CONCURRENCY: usize = 8;
const DEFAULT_WARMUP_TIMEOUT_MS: u64 = 15_000;
const MIN_WARMUP_TIMEOUT_MS: u64 = 1_000;
const MAX_WARMUP_TIMEOUT_MS: u64 = 60_000;

fn estimated_artifact_weight(artifact_type: &str, byte_len: usize) -> u64 {
    let estimated = if artifact_type.eq_ignore_ascii_case("fds") {
        byte_len.saturating_mul(2)
    } else {
        byte_len
    };
    u64::try_from(estimated.max(1)).unwrap_or(u64::MAX)
}

type WarmupArtifactRow = (Uuid, String, Arc<[u8]>);

fn select_artifacts_within_budget(
    rows: Vec<(Uuid, String, Vec<u8>)>,
    budget_bytes: u64,
) -> (Vec<WarmupArtifactRow>, usize) {
    let mut selected = Vec::with_capacity(rows.len());
    let mut used_bytes: u64 = 0;
    let total = rows.len();
    for (id, artifact_type, content) in rows {
        let weight = estimated_artifact_weight(&artifact_type, content.len());
        if used_bytes.saturating_add(weight) > budget_bytes {
            let skipped = total.saturating_sub(selected.len());
            return (selected, skipped);
        }
        used_bytes = used_bytes.saturating_add(weight);
        selected.push((id, artifact_type, Arc::from(content)));
    }
    (selected, 0)
}

fn artifact_cache_weight(entry: &CachedArtifact) -> u32 {
    let estimated = if entry.descriptor_pool.is_some() {
        entry.bytes.len().saturating_mul(2)
    } else {
        entry.bytes.len()
    };
    u32::try_from(estimated.max(1)).unwrap_or(u32::MAX)
}

fn decode_cached_artifact(artifact_type: &str, bytes: Arc<[u8]>) -> Result<CachedArtifact, String> {
    if artifact_type.eq_ignore_ascii_case("fds") {
        let pool = decode_grpc_descriptor_pool(&bytes)
            .map_err(|e| format!("ARTIFACT_DECODE_FAILED: {e}"))?;
        Ok(CachedArtifact {
            bytes,
            descriptor_pool: Some(pool),
        })
    } else {
        Ok(CachedArtifact {
            bytes,
            descriptor_pool: None,
        })
    }
}

/// bypass 返回给网关、要求带全量配置重发的错误前缀。
const CONFIG_CACHE_MISS_PREFIX: &str = "CONFIG_CACHE_MISS";

struct SecretOwners<'a> {
    supplier_kind: &'a str,
    supplier_id: &'a str,
    egress_kind: &'a str,
    egress_id: &'a str,
}

fn validate_secret_owner<'a>(
    owner_kind: &'a str,
    owner_id: &'a str,
    err_prefix: &str,
    label: &str,
) -> Result<(&'a str, &'a str), String> {
    let kind = owner_kind.trim();
    let id = owner_id.trim();
    if kind.is_empty() || id.is_empty() {
        return Err(format!(
            "{err_prefix}: {label} secret owner_kind and owner_id must not be empty"
        ));
    }
    Ok((kind, id))
}

fn scoped_config_cache_key(owner_kind: &str, owner_id: &str, hash_lower: &str) -> String {
    format!("{owner_kind}:{owner_id}:{hash_lower}")
}

fn supplier_config_has_secrets(cfg: &SupplierConfig) -> bool {
    let has_creds = cfg
        .auth_flow
        .as_ref()
        .is_some_and(|auth| auth.credentials.values().any(|v| !v.is_empty()));
    let has_tls_key = cfg
        .tls
        .as_ref()
        .and_then(|tls| tls.client_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty());
    has_creds || has_tls_key
}

fn egress_spec_has_secrets(spec: &ChannelEgressSpec) -> bool {
    spec.tls
        .as_ref()
        .and_then(|tls| tls.client_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty())
}

fn parse_cached_supplier_config(
    owner_kind: &str,
    owner_id: &str,
    hash: String,
    json: &str,
) -> Result<CachedSupplierConfig, String> {
    let mut cfg: SupplierConfig = serde_json::from_str(json).map_err(|e| {
        UpstreamMetricsRecorder::record_config_cache("supplier", "invalid");
        format!("invalid supplier_config JSON: {e}")
    })?;
    if supplier_config_has_secrets(&cfg) {
        let keyring = mazbri_core::supplier_secrets_key().map_err(|e| {
            UpstreamMetricsRecorder::record_config_cache("supplier", "invalid");
            format!("decrypt supplier credentials failed: {e}")
        })?;
        cfg = cfg
            .decrypt_credentials_for_runtime(&keyring, owner_kind, owner_id)
            .map_err(|e| {
                UpstreamMetricsRecorder::record_config_cache("supplier", "invalid");
                format!("decrypt supplier credentials failed: {e}")
            })?;
    }
    let mut credentials = HashMap::new();
    if let Some(ref auth) = cfg.auth_flow {
        credentials.clone_from(&auth.credentials);
    }
    let pipeline_keys = Arc::new(pipeline_keys_from_credentials(&credentials));
    UpstreamMetricsRecorder::record_config_cache("supplier", "miss");
    Ok(CachedSupplierConfig {
        hash,
        config: Arc::new(cfg),
        credentials,
        pipeline_keys,
    })
}

fn parse_cached_egress_spec(
    owner_kind: &str,
    owner_id: &str,
    hash: String,
    full: &str,
) -> Result<CachedEgressSpec, String> {
    let value: serde_json::Value = serde_json::from_str(full).map_err(|e| {
        UpstreamMetricsRecorder::record_config_cache("egress", "invalid");
        format!("invalid egress_spec JSON: {e}")
    })?;
    let mut spec = parse_and_validate_egress(&value).map_err(|e| {
        UpstreamMetricsRecorder::record_config_cache("egress", "invalid");
        e.to_string()
    })?;
    if egress_spec_has_secrets(&spec) {
        let keyring = mazbri_core::supplier_secrets_key().map_err(|e| {
            UpstreamMetricsRecorder::record_config_cache("egress", "invalid");
            format!("decrypt egress secrets failed: {e}")
        })?;
        spec = spec
            .decrypt_secrets_for_runtime(&keyring, owner_kind, owner_id)
            .map_err(|e| {
                UpstreamMetricsRecorder::record_config_cache("egress", "invalid");
                format!("decrypt egress secrets failed: {e}")
            })?;
    }
    UpstreamMetricsRecorder::record_config_cache("egress", "miss");
    Ok(CachedEgressSpec {
        hash,
        spec: Arc::new(spec),
    })
}

impl MazbriBypassServiceImpl {
    pub fn new(
        client: Arc<reqwest::Client>,
        ssrf_checker: SsrfChecker,
        service_name: impl Into<Arc<str>>,
        db: Arc<PgPool>,
    ) -> Self {
        let engine = RuntimeEngine::new(client, ssrf_checker)
            .with_observer(Arc::new(crate::metrics::BypassRuntimeObserver));
        Self {
            engine,
            service_name: service_name.into(),
            instance_id: Arc::from(Uuid::new_v4().to_string()),
            db,
            supplier_config_cache: Cache::builder()
                .max_capacity(4_096)
                .time_to_idle(CONFIG_CACHE_IDLE)
                .build(),
            egress_spec_cache: Cache::builder()
                .max_capacity(4_096)
                .time_to_idle(CONFIG_CACHE_IDLE)
                .build(),
            artifact_cache: FutureCache::builder()
                .max_capacity(ARTIFACT_CACHE_MAX_BYTES)
                .weigher(|_k: &String, v: &CachedArtifact| artifact_cache_weight(v))
                .time_to_idle(ARTIFACT_CACHE_IDLE)
                .build(),
            user_agent: Arc::from(""),
            log_tx: spawn_bypass_log_worker(),
        }
    }

    #[must_use]
    pub fn with_http_client_defaults(mut self, defaults: HttpClientDefaults) -> Self {
        self.user_agent = Arc::from(defaults.user_agent.as_str());
        self.engine = self.engine.with_http_client_defaults(defaults);
        self
    }

    #[must_use]
    pub fn engine(&self) -> &RuntimeEngine {
        &self.engine
    }

    #[must_use]
    pub fn with_options(mut self, options: RuntimeOptions) -> Self {
        self.engine = self.engine.with_options(options);
        self
    }

    fn resolve_supplier_config(
        &self,
        owner_kind: &str,
        owner_id: &str,
        hash: &str,
        full: &str,
    ) -> Result<Option<CachedSupplierConfig>, String> {
        let hash = hash.trim();
        let full = full.trim();
        if hash.is_empty() && full.is_empty() {
            return Ok(None);
        }
        let (owner_kind, owner_id) =
            validate_secret_owner(owner_kind, owner_id, "CONFIG_INVALID", "supplier")?;
        if !hash.is_empty() {
            let hash_lower = hash.to_ascii_lowercase();
            let cache_key = scoped_config_cache_key(owner_kind, owner_id, &hash_lower);
            if let Some(cached) = self.supplier_config_cache.get(&cache_key)
                && cached.hash.eq_ignore_ascii_case(hash)
            {
                UpstreamMetricsRecorder::record_config_cache("supplier", "hit");
                return Ok(Some(cached));
            }
        }
        if !full.is_empty() {
            let computed = hash_config_json(full);
            if !hash.is_empty() && !computed.eq_ignore_ascii_case(hash) {
                UpstreamMetricsRecorder::record_config_cache("supplier", "invalid");
                return Err(
                    "CONFIG_INVALID: supplier_config_json sha256 does not match supplier_config_hash"
                        .to_string(),
                );
            }
            let cache_key = scoped_config_cache_key(owner_kind, owner_id, &computed);
            let entry = self
                .supplier_config_cache
                .try_get_with(cache_key, || {
                    parse_cached_supplier_config(owner_kind, owner_id, computed, full)
                })
                .map_err(|e| e.as_ref().clone())?;
            return Ok(Some(entry));
        }
        UpstreamMetricsRecorder::record_config_cache("supplier", "miss");
        Err(
            "CONFIG_CACHE_MISS: supplier config hash not in bypass cache; resend full supplier_config_json"
                .to_string(),
        )
    }

    fn resolve_egress_spec(
        &self,
        owner_kind: &str,
        owner_id: &str,
        hash: &str,
        full: &str,
    ) -> Result<Arc<ChannelEgressSpec>, String> {
        let hash = hash.trim();
        let full = full.trim();
        let (owner_kind, owner_id) =
            validate_secret_owner(owner_kind, owner_id, "SPEC_INVALID", "egress")?;
        if !hash.is_empty() {
            let hash_lower = hash.to_ascii_lowercase();
            let cache_key = scoped_config_cache_key(owner_kind, owner_id, &hash_lower);
            if let Some(cached) = self.egress_spec_cache.get(&cache_key)
                && cached.hash.eq_ignore_ascii_case(hash)
            {
                UpstreamMetricsRecorder::record_config_cache("egress", "hit");
                return Ok(cached.spec);
            }
        }
        if !full.is_empty() {
            let computed = hash_egress_spec_json(full);
            if !hash.is_empty() && !computed.eq_ignore_ascii_case(hash) {
                UpstreamMetricsRecorder::record_config_cache("egress", "invalid");
                return Err(
                    "SPEC_INVALID: egress_spec_json sha256 does not match egress_spec_hash".into(),
                );
            }
            let cache_key = scoped_config_cache_key(owner_kind, owner_id, &computed);
            return self
                .egress_spec_cache
                .try_get_with(cache_key, || {
                    parse_cached_egress_spec(owner_kind, owner_id, computed, full)
                })
                .map(|c| c.spec)
                .map_err(|e| e.as_ref().clone());
        }
        if hash.is_empty() {
            return Err("SPEC_INVALID: missing egress_spec_json".into());
        }
        UpstreamMetricsRecorder::record_config_cache("egress", "miss");
        Err(
            "CONFIG_CACHE_MISS: egress spec hash not in bypass cache; resend egress_spec_json"
                .into(),
        )
    }

    async fn load_artifact(&self, artifact_id: &str) -> Result<Option<CachedArtifact>, String> {
        let id = artifact_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let uuid = Uuid::parse_str(id)
            .map_err(|_| format!("ARTIFACT_INVALID: artifact_id '{id}' is not a UUID"))?;
        let db = Arc::clone(&self.db);
        let id_owned = uuid.to_string();
        self.artifact_cache
            .try_get_with(id_owned.clone(), async move {
                let db_span = tracing::info_span!("artifact_db_load", artifact_id = %id_owned);
                let row: Option<(String, Vec<u8>)> = sqlx::query_as(
                    "SELECT artifact_type, content FROM upstream_artifacts WHERE id = $1",
                )
                .bind(uuid)
                .fetch_optional(db.as_ref())
                .instrument(db_span)
                .await
                .map_err(|e| format!("ARTIFACT_LOAD_FAILED: {e}"))?;
                let Some((artifact_type, bytes)) = row else {
                    return Err(format!(
                        "ARTIFACT_MISSING: upstream_artifacts id={id_owned} not found"
                    ));
                };
                let bytes: Arc<[u8]> = Arc::from(bytes);
                if artifact_type.eq_ignore_ascii_case("fds") {
                    let decode_span = tracing::info_span!(
                        "artifact_fds_decode",
                        artifact_id = %id_owned,
                        bytes_len = bytes.len(),
                    );
                    let bytes_for_decode = Arc::clone(&bytes);
                    tokio::task::spawn_blocking(move || {
                        decode_cached_artifact(&artifact_type, bytes_for_decode)
                    })
                    .instrument(decode_span)
                    .await
                    .map_err(|e| format!("ARTIFACT_DECODE_TASK_FAILED: {e}"))?
                } else {
                    decode_cached_artifact(&artifact_type, bytes)
                }
            })
            .await
            .map(Some)
            .map_err(|e| e.as_ref().clone())
    }

    /// 启动期受控预热 `artifact_cache`（仅查询 `upstream_artifacts` 本表，遵守服务表边界）。
    pub async fn warm_artifacts(&self, shutdown: mazbri_service::CancellationToken) {
        if shutdown.is_cancelled() {
            return;
        }
        let started = Instant::now();
        let rows: Vec<(Uuid, String, Vec<u8>)> = match sqlx::query_as(
            "SELECT id, artifact_type, content \
             FROM upstream_artifacts \
             WHERE octet_length(content) <= $1 \
             ORDER BY COALESCE(updated_at, created_at) DESC NULLS LAST, id DESC \
             LIMIT $2",
        )
        .bind(ARTIFACT_WARMUP_MAX_ITEM_BYTES)
        .bind(ARTIFACT_WARMUP_MAX_ROWS)
        .fetch_all(self.db.as_ref())
        .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Artifact cache startup warmup query failed"
                );
                return;
            }
        };

        let (selected, skipped_budget) =
            select_artifacts_within_budget(rows, ARTIFACT_WARMUP_BUDGET_BYTES);
        let (loaded, failed, weighted_bytes) =
            self.load_warmup_artifacts(selected, &shutdown).await;
        let elapsed_ms = mazbri_core::num::millis_u64(started.elapsed());
        tracing::info!(
            loaded,
            skipped_budget,
            failed,
            weighted_bytes,
            elapsed_ms,
            "Artifact cache startup warmup completed"
        );
    }

    async fn load_warmup_artifacts(
        &self,
        selected: Vec<WarmupArtifactRow>,
        shutdown: &mazbri_service::CancellationToken,
    ) -> (usize, usize, u64) {
        let mut loaded = 0usize;
        let mut failed = 0usize;
        let mut weighted_bytes = 0u64;
        let mut stream = futures::stream::iter(selected)
            .map(|(id, artifact_type, bytes)| {
                let shutdown = shutdown.clone();
                async move {
                    if shutdown.is_cancelled() {
                        return None;
                    }
                    let decoded = if artifact_type.eq_ignore_ascii_case("fds") {
                        tokio::task::spawn_blocking(move || {
                            decode_cached_artifact(&artifact_type, bytes)
                        })
                        .await
                        .map_err(|e| format!("ARTIFACT_DECODE_TASK_FAILED: {e}"))
                        .and_then(|res| res)
                    } else {
                        decode_cached_artifact(&artifact_type, bytes)
                    };
                    if shutdown.is_cancelled() {
                        return None;
                    }
                    Some((id, decoded))
                }
            })
            .buffer_unordered(ARTIFACT_WARMUP_DECODE_CONCURRENCY);

        while let Some(item) = stream.next().await {
            let Some((id, decoded)) = item else {
                continue;
            };
            match decoded {
                Ok(cached) => {
                    weighted_bytes =
                        weighted_bytes.saturating_add(u64::from(artifact_cache_weight(&cached)));
                    self.artifact_cache.insert(id.to_string(), cached).await;
                    loaded += 1;
                }
                Err(err) => {
                    tracing::warn!(
                        artifact_id = %id,
                        error = %err,
                        "Artifact cache warmup skipped invalid artifact"
                    );
                    failed += 1;
                }
            }
        }
        (loaded, failed, weighted_bytes)
    }

    /// `BypassHttpProxyService/Warmup`（无业务副作用的实例级预热 RPC）。
    pub async fn warmup(
        &self,
        request: Request<upstream_proto::WarmupRequest>,
    ) -> Response<upstream_proto::WarmupResponse> {
        let req = request.into_inner();
        let total = u32::try_from(req.channels.len()).unwrap_or(u32::MAX);
        if req
            .skip_instance_ids
            .iter()
            .any(|id| id == self.instance_id.as_ref())
        {
            return Response::new(upstream_proto::WarmupResponse {
                instance_id: self.instance_id.as_ref().to_string(),
                already_warmed: true,
                total,
                succeeded: 0,
                failed: 0,
                results: Vec::new(),
            });
        }

        let started = Instant::now();
        let timeout_ms = if req.timeout_ms == 0 {
            DEFAULT_WARMUP_TIMEOUT_MS
        } else {
            req.timeout_ms
                .clamp(MIN_WARMUP_TIMEOUT_MS, MAX_WARMUP_TIMEOUT_MS)
        };
        let mut results = Vec::with_capacity(req.channels.len());
        let mut timed_out = false;
        let run_fut = async {
            let mut stream = futures::stream::iter(req.channels)
                .map(|item| self.warmup_single_channel(item))
                .buffer_unordered(WARMUP_CHANNEL_CONCURRENCY);
            while let Some(res) = stream.next().await {
                results.push(res);
            }
        };
        if tokio::time::timeout(Duration::from_millis(timeout_ms), run_fut)
            .await
            .is_err()
        {
            timed_out = true;
        }

        let mut succeeded = 0u32;
        let mut failed = 0u32;
        let mut tokens_warmed = 0u32;
        let mut ws_conns_warmed = 0u32;
        for res in &results {
            if res.error.is_empty() {
                succeeded = succeeded.saturating_add(1);
            } else {
                failed = failed.saturating_add(1);
            }
            if res.token_warmed {
                tokens_warmed = tokens_warmed.saturating_add(1);
            }
            ws_conns_warmed = ws_conns_warmed.saturating_add(res.ws_connections_warmed);
        }
        if timed_out {
            let remaining = total.saturating_sub(succeeded.saturating_add(failed));
            failed = failed.saturating_add(remaining);
        }

        let elapsed_ms = mazbri_core::num::millis_u64(started.elapsed());
        if failed > 0 || timed_out {
            tracing::warn!(
                instance_id = %self.instance_id,
                total,
                succeeded,
                failed,
                tokens_warmed,
                ws_conns_warmed,
                timed_out,
                elapsed_ms,
                "Bypass channel warmup finished with partial failures"
            );
        } else {
            tracing::debug!(
                instance_id = %self.instance_id,
                total,
                succeeded,
                tokens_warmed,
                ws_conns_warmed,
                elapsed_ms,
                "Bypass channel warmup succeeded"
            );
        }

        Response::new(upstream_proto::WarmupResponse {
            instance_id: self.instance_id.as_ref().to_string(),
            already_warmed: false,
            total,
            succeeded,
            failed,
            results,
        })
    }

    async fn warmup_single_channel(
        &self,
        item: upstream_proto::WarmupChannelItem,
    ) -> upstream_proto::WarmupChannelResult {
        let mut res = upstream_proto::WarmupChannelResult {
            channel_id: item.channel_id.clone(),
            config_cached: false,
            token_warmed: false,
            ws_connections_warmed: 0,
            artifact_warmed: false,
            error: String::new(),
        };
        let supplier_id = item.supplier_id.trim();
        if supplier_id.is_empty() {
            res.error = "CONFIG_INVALID: supplier_id must not be empty".to_string();
            return res;
        }
        let channel_id = item.channel_id.trim();
        if channel_id.is_empty() {
            res.error = "SPEC_INVALID: channel_id must not be empty".to_string();
            return res;
        }
        let cached_supplier = match self.resolve_supplier_config(
            SECRET_OWNER_KIND_SUPPLIER,
            supplier_id,
            &item.supplier_config_hash,
            &item.supplier_config_json,
        ) {
            Ok(cfg) => cfg,
            Err(err) => {
                res.error = err;
                return res;
            }
        };
        let spec = match self.resolve_egress_spec(
            SECRET_OWNER_KIND_CHANNEL,
            channel_id,
            &item.egress_spec_hash,
            &item.egress_spec_json,
        ) {
            Ok(spec) => spec,
            Err(err) => {
                res.error = err;
                return res;
            }
        };
        res.config_cached = true;

        if let Some(id) = spec
            .artifact_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match self.load_artifact(id).await {
                Ok(Some(_)) => res.artifact_warmed = true,
                Ok(None) => {}
                Err(err) => {
                    res.error = err;
                    return res;
                }
            }
        }

        let empty_creds = HashMap::new();
        let (supplier_cfg, creds) = match cached_supplier.as_ref() {
            Some(c) => (Some(Arc::clone(&c.config)), &c.credentials),
            None => (None, &empty_creds),
        };
        let desired_ws = usize::try_from(item.ws_connections).unwrap_or(0);
        match self
            .engine
            .warm_channel(
                supplier_cfg,
                Arc::clone(&spec),
                creds,
                &item.supplier_id,
                &item.channel_id,
                desired_ws,
            )
            .await
        {
            Ok(outcome) => {
                res.token_warmed = outcome.token_warmed;
                res.ws_connections_warmed =
                    u32::try_from(outcome.ws_connections_warmed).unwrap_or(u32::MAX);
            }
            Err(err) => {
                res.error = err.to_string();
            }
        }
        res
    }
}

struct OnceOutcome {
    response: upstream_proto::InvokeResponse,
    trace_stages: Vec<StageResult>,
    response_headers: BTreeMap<String, String>,
}

impl MazbriBypassServiceImpl {
    /// `BypassHttpProxyService/Execute`（gRPC 入口）。
    pub async fn execute(
        &self,
        request: Request<upstream_proto::InvokeRequest>,
    ) -> Response<upstream_proto::InvokeResponse> {
        Response::new(self.execute_invoke(request.into_inner()).await)
    }

    /// 生产 gRPC 数据面 invoke 执行面（不采集报文快照与脱敏流水线，保持零额外开销）。
    pub async fn execute_invoke(
        &self,
        req: upstream_proto::InvokeRequest,
    ) -> upstream_proto::InvokeResponse {
        let supplier_id = req.supplier_id.trim().to_string();
        if supplier_id.is_empty() {
            return invoke_error("CONFIG_INVALID: supplier_id must not be empty".to_string());
        }
        let channel_id = req.channel_id.trim().to_string();
        if channel_id.is_empty() {
            return invoke_error("SPEC_INVALID: channel_id must not be empty".to_string());
        }
        let owners = SecretOwners {
            supplier_kind: SECRET_OWNER_KIND_SUPPLIER,
            supplier_id: &supplier_id,
            egress_kind: SECRET_OWNER_KIND_CHANNEL,
            egress_id: &channel_id,
        };
        let options = ExecuteOptions {
            max_body_capture_bytes: 0,
            mask_secrets: false,
            collect_trace: false,
        };
        let (outcome, _) = self
            .run_traced_invoke(req, &owners, ExecuteMode::Production, options)
            .await;
        outcome.response
    }

    /// 管理探针 HTTP 执行面：复用同一连接池与适配器内核，同时回传脱敏流水线阶段、响应头与 `trace_id`。
    pub async fn execute_probe_invoke(
        &self,
        mut probe_req: ProbeInvokeRequest,
    ) -> ProbeInvokeResponse {
        let supplier_owner_kind = std::mem::take(&mut probe_req.supplier_secret_owner_kind);
        let supplier_owner_id = std::mem::take(&mut probe_req.supplier_secret_owner_id);
        let egress_owner_kind = std::mem::take(&mut probe_req.egress_secret_owner_kind);
        let egress_owner_id = std::mem::take(&mut probe_req.egress_secret_owner_id);
        let owners = SecretOwners {
            supplier_kind: &supplier_owner_kind,
            supplier_id: &supplier_owner_id,
            egress_kind: &egress_owner_kind,
            egress_id: &egress_owner_id,
        };
        let req: upstream_proto::InvokeRequest = probe_req.into();
        let options = ExecuteOptions {
            max_body_capture_bytes: 64 * 1024,
            mask_secrets: true,
            collect_trace: true,
        };
        let (outcome, trace_id) = self
            .run_traced_invoke(req, &owners, ExecuteMode::Business, options)
            .await;
        let mut probe_resp = ProbeInvokeResponse::from(outcome.response);
        probe_resp.response_headers = outcome.response_headers;
        if !outcome.trace_stages.is_empty() {
            probe_resp.stages_json =
                serde_json::to_string(&outcome.trace_stages).unwrap_or_default();
        }
        probe_resp.trace_id = trace_id;
        probe_resp
    }

    async fn run_traced_invoke(
        &self,
        req: upstream_proto::InvokeRequest,
        owners: &SecretOwners<'_>,
        mode: ExecuteMode,
        options: ExecuteOptions,
    ) -> (OnceOutcome, String) {
        let start_time = Instant::now();
        let span = tracing::info_span!(
            "BypassHttpProxyService.Execute",
            otel.kind = "server",
            request_id = %req.request_id,
            attempt_order = i64::from(req.attempt_order),
            channel_id = %req.channel_id
        );
        let trace_context = bypass_trace_context(&req, &span);
        let trace_id = trace_context.trace_id.to_string();
        let outcome = async {
            let (outcome, spec) = match self.resolve_egress_spec(
                owners.egress_kind,
                owners.egress_id,
                &req.egress_spec_hash,
                &req.egress_spec_json,
            ) {
                Ok(spec) => {
                    let out = self.execute_once(&req, owners, &spec, mode, options).await;
                    (out, Some(spec))
                }
                Err(error) => (OnceOutcome::error(error), None),
            };
            if outcome.response.error.starts_with(CONFIG_CACHE_MISS_PREFIX) {
                emit_config_cache_miss(&req, &trace_context, &outcome.response.error);
                return outcome;
            }
            let duration_us = mazbri_core::num::micros_u64(start_time.elapsed());
            let snapshot = self.capture_log_snapshot(
                req,
                trace_context,
                spec.as_deref(),
                &outcome.response,
                duration_us,
            );
            self.enqueue_log_snapshot(snapshot);
            outcome
        }
        .instrument(span)
        .await;
        (outcome, trace_id)
    }

    fn enqueue_log_snapshot(&self, snapshot: BypassLogSnapshot) {
        let Some(ref tx) = self.log_tx else {
            snapshot.emit();
            return;
        };
        PENDING_BYPASS_LOGS.fetch_add(1, Ordering::AcqRel);
        if let Err(err) = tx.try_send(snapshot) {
            let snapshot = match err {
                mpsc::error::TrySendError::Full(s) | mpsc::error::TrySendError::Closed(s) => s,
            };
            if PENDING_BYPASS_LOGS.fetch_sub(1, Ordering::AcqRel) == 1 {
                LOG_DRAIN_NOTIFY.notify_waiters();
            }
            snapshot.emit();
        }
    }

    fn capture_log_snapshot(
        &self,
        req: upstream_proto::InvokeRequest,
        trace_context: TraceContext,
        spec: Option<&ChannelEgressSpec>,
        response: &upstream_proto::InvokeResponse,
        duration_us: u64,
    ) -> BypassLogSnapshot {
        let request_bytes = req.payload_json.len() as u64;
        BypassLogSnapshot {
            service_name: Arc::clone(&self.service_name),
            user_agent: Arc::clone(&self.user_agent),
            trace_context,
            tenant_id: req.tenant_id,
            tenant_code: req.tenant_code,
            product_id: req.product_id,
            supplier_id: req.supplier_id,
            supplier_code: req.supplier_code,
            channel_id: req.channel_id,
            channel_code: req.channel_code,
            attempt_order: req.attempt_order,
            request_bytes,
            response_bytes: response.payload_json.len() as u64,
            spec_method_upper: spec.map(|s| s.request.method.to_ascii_uppercase()),
            route_template: spec.map_or_default(|s| s.request.path.clone()),
            response_success: response.success,
            response_error: response.error.clone(),
            biz_error_code: response.biz_error.as_ref().map(|b| b.code.clone()),
            upstream_meta: response.upstream_meta.clone(),
            retry_reasons: response.retry_reasons.clone(),
            duration_us,
        }
    }

    /// `BypassHttpProxyService/Health`.
    #[must_use]
    pub fn health(&self) -> Response<upstream_proto::HealthResponse> {
        Response::new(upstream_proto::HealthResponse {
            status: "ok".to_string(),
            service: self.service_name.as_ref().to_string(),
            timestamp: chrono::Utc::now().timestamp(),
        })
    }

    /// 执行一次上游调用，返回结果与各阶段耗时（运行时三段 + 本地 `response_decode`）。
    async fn execute_once(
        &self,
        req: &upstream_proto::InvokeRequest,
        owners: &SecretOwners<'_>,
        spec: &Arc<ChannelEgressSpec>,
        mode: ExecuteMode,
        options: ExecuteOptions,
    ) -> OnceOutcome {
        let start_time = Instant::now();
        let cached_supplier = match self.resolve_supplier_config(
            owners.supplier_kind,
            owners.supplier_id,
            &req.supplier_config_hash,
            &req.supplier_config_json,
        ) {
            Ok(cfg) => cfg,
            Err(error) => return OnceOutcome::error(error),
        };
        let passthrough_req =
            mazbri_upstream_runtime::can_passthrough_request_json(spec, mode, &options);
        let prepared_payload = match prepare_invoke_payload(&req.payload_json, passthrough_req) {
            Ok(pair) => pair,
            Err(error) => return OnceOutcome::error(error),
        };
        let artifact = match spec.artifact_id.as_deref().map(str::trim) {
            Some(id) if !id.is_empty() => match self.load_artifact(id).await {
                Ok(art) => art,
                Err(error) => return OnceOutcome::error(error),
            },
            _ => None,
        };
        let collect_probe_meta = options.collect_trace;
        let input = build_invoke_input(
            req,
            spec,
            cached_supplier,
            prepared_payload,
            artifact,
            mode,
            options,
        );
        let mut result = self.engine.invoke(input).await;
        let duration = start_time.elapsed().as_secs_f64();
        let retries = InternalRetries::of(&result);
        let trace_stages = if collect_probe_meta {
            std::mem::take(&mut result.stages)
        } else {
            Vec::new()
        };
        let response_headers = if collect_probe_meta {
            result.response.as_ref().map_or_default(|r| {
                r.headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
        } else {
            BTreeMap::new()
        };
        let decode_span = tracing::info_span!(
            "response_decode",
            attempt_order = i64::from(req.attempt_order),
            channel_id = %req.channel_id,
            adapter = %spec.adapter,
        );
        let response =
            decode_span.in_scope(|| finalize_invoke_response(result, &spec.adapter, duration));
        if !response.success {
            let err_code = response.error.split(':').next().unwrap_or_default();
            if !err_code.is_empty() {
                mazbri_core::trace_spans::set_span_attr(
                    &decode_span,
                    "error_code",
                    err_code.to_string(),
                );
            }
            mazbri_core::trace_spans::set_span_attr(&decode_span, "error_stage", "response_decode");
            mazbri_core::trace_spans::set_span_error(&decode_span, response.error.clone());
        }
        drop(decode_span);
        OnceOutcome {
            response: retries.attach(response),
            trace_stages,
            response_headers,
        }
    }
}

impl OnceOutcome {
    fn error(error: String) -> Self {
        Self {
            response: invoke_error(error),
            trace_stages: Vec::new(),
            response_headers: BTreeMap::new(),
        }
    }
}

fn build_invoke_input(
    req: &upstream_proto::InvokeRequest,
    spec: &Arc<ChannelEgressSpec>,
    cached_supplier: Option<CachedSupplierConfig>,
    prepared_payload: (serde_json::Value, Option<String>),
    artifact: Option<CachedArtifact>,
    mode: ExecuteMode,
    options: ExecuteOptions,
) -> InvokeInput {
    let (payload, raw_payload_json) = prepared_payload;
    let (config, credentials, pipeline_keys) = match cached_supplier {
        Some(c) => (Some(c.config), c.credentials, Some(c.pipeline_keys)),
        None => (None, HashMap::new(), None),
    };
    let timeout = if req.timeout_ms > 0 {
        Duration::from_millis(req.timeout_ms)
    } else {
        mazbri_upstream_runtime::resolve_timeout(
            0,
            spec.timeout_ms.or_else(|| {
                config
                    .as_ref()
                    .and_then(|c| c.timeouts.as_ref())
                    .and_then(|t| t.total_ms)
            }),
        )
    };
    let (artifact_bytes, descriptor_pool) = match artifact {
        Some(a) => (Some(a.bytes), a.descriptor_pool),
        None => (None, None),
    };
    InvokeInput {
        supplier_id: req.supplier_id.clone(),
        supplier_code: req.supplier_code.clone(),
        channel_id: req.channel_id.clone(),
        request_id: req.request_id.clone(),
        payload,
        raw_payload_json,
        spec: Arc::clone(spec),
        spec_validated: true,
        config,
        timeout,
        mode,
        options,
        credentials,
        pipeline_keys,
        artifact_bytes,
        descriptor_pool,
        cache_key: None,
    }
}

fn finalize_invoke_response(
    result: mazbri_upstream_runtime::InvokeResult,
    adapter: &str,
    duration: f64,
) -> upstream_proto::InvokeResponse {
    if let Some(ref code) = result.error_code {
        let err_msg = result
            .error_message
            .clone()
            .unwrap_or_else(|| "upstream invoke failed".into());
        let mut failed = invoke_failure(code, err_msg, adapter, duration);
        failed.upstream_meta = result
            .upstream_meta
            .clone()
            .filter(|m| m.status > 0 || m.latency_us > 0 || m.latency_ms > 0)
            .map(|m| proto_upstream_meta(m, false));
        failed
    } else {
        invoke_success(result, adapter, duration)
    }
}

/// 运行时内部重试，成功与失败路径都透传给网关（计入访问日志 `retry_count`）。
struct InternalRetries {
    count: u32,
    reasons: Vec<String>,
}

impl InternalRetries {
    fn of(result: &mazbri_upstream_runtime::InvokeResult) -> Self {
        Self {
            count: result.internal_retries,
            reasons: result
                .retry_reasons
                .iter()
                .map(|r| r.label().to_string())
                .collect(),
        }
    }

    fn attach(
        self,
        mut response: upstream_proto::InvokeResponse,
    ) -> upstream_proto::InvokeResponse {
        response.internal_retries = self.count;
        response.retry_reasons = self.reasons;
        response
    }
}

fn invoke_failure(
    code: &str,
    err_msg: String,
    adapter: &str,
    duration: f64,
) -> upstream_proto::InvokeResponse {
    if code == "SSRF_BLOCKED" || err_msg.contains("SSRF") {
        UpstreamMetricsRecorder::record_ssrf(&err_msg);
        UpstreamMetricsRecorder::record_failure(adapter, "ssrf");
    } else if code == "AUTH_TOKEN_FAILED" {
        UpstreamMetricsRecorder::record_token_fetch("error");
    } else if code == "UPSTREAM_AUTH_REJECTED" {
        UpstreamMetricsRecorder::observe_duration(adapter, "auth_rejected", duration);
    } else if err_msg.contains("timeout") || err_msg.contains("Timeout") {
        UpstreamMetricsRecorder::record_timeout(adapter);
        UpstreamMetricsRecorder::observe_duration(adapter, "timeout", duration);
    } else {
        UpstreamMetricsRecorder::record_transport_error(adapter);
        UpstreamMetricsRecorder::observe_duration(adapter, "transport", duration);
    }
    let error = if code == "SSRF_BLOCKED" {
        format!("SSRF Violation: {err_msg}")
    } else if code == "AUTH_TOKEN_FAILED" {
        format!("Dynamic Auth Token Retrieval Error: {err_msg}")
    } else if code == "UPSTREAM_AUTH_REJECTED" {
        format!("{UPSTREAM_AUTH_REJECTED_PREFIX}{err_msg}")
    } else if code == "CONFIG_CACHE_MISS" || err_msg.contains("CONFIG_CACHE") {
        err_msg
    } else {
        format!("Transparent Bypass Outbound Error: {err_msg}")
    };
    invoke_error(error)
}

const fn is_payload_too_large_code(code: &str) -> bool {
    code.len() == "PAYLOAD_TOO_LARGE".len() && code.eq_ignore_ascii_case("PAYLOAD_TOO_LARGE")
}

fn effective_bypass_http_status(
    upstream_status: u16,
    response_success: bool,
    biz_error_code: Option<&str>,
) -> u16 {
    match upstream_status {
        0 => {
            if let Some(code) = biz_error_code {
                if is_payload_too_large_code(code) {
                    413
                } else {
                    400
                }
            } else if response_success {
                200
            } else {
                502
            }
        }
        s => s,
    }
}

fn invoke_success(
    result: mazbri_upstream_runtime::InvokeResult,
    spec_adapter: &str,
    duration: f64,
) -> upstream_proto::InvokeResponse {
    let adapter = spec_adapter;
    let metric_result = if result.ok { "ok" } else { "biz" };
    let raw_status = result.upstream_meta.as_ref().map_or(0, |m| m.status);
    let biz_code = result.biz_error.as_ref().map(|b| b.code.as_str());
    let effective_status =
        effective_bypass_http_status(raw_status, result.error_code.is_none(), biz_code);
    let status_code =
        reqwest::StatusCode::from_u16(effective_status).unwrap_or(reqwest::StatusCode::OK);
    UpstreamMetricsRecorder::record_response(adapter, status_code, metric_result);
    UpstreamMetricsRecorder::observe_duration(adapter, metric_result, duration);
    if result.token.is_some() {
        UpstreamMetricsRecorder::record_token_fetch("ok");
    }

    let (payload_json, payload_validated_json) = if let Some(raw) = result.raw_payload_json {
        let valid = !raw.trim_ascii().is_empty();
        if valid {
            debug_assert!(
                serde_json::from_str::<&serde_json::value::RawValue>(&raw).is_ok(),
                "raw_payload_json must be valid JSON"
            );
        }
        (raw, valid)
    } else if let Some(value) = result.payload.as_ref() {
        match serde_json::to_string(value) {
            Ok(s) => {
                let valid = !s.trim_ascii().is_empty();
                (s, valid)
            }
            Err(_) => (String::new(), false),
        }
    } else {
        (String::new(), false)
    };
    let biz_error = result.biz_error.map(|b| upstream_proto::InvokeBizError {
        code: b.code,
        message: b.message,
        details_json: b
            .details
            .and_then(|d| serde_json::to_string(&d).ok())
            .unwrap_or_default(),
    });
    let meta = result
        .upstream_meta
        .unwrap_or(mazbri_upstream_runtime::UpstreamMeta {
            adapter: spec_adapter.to_string(),
            latency_ms: result.latency_ms,
            latency_us: result.latency_ms.saturating_mul(1_000),
            ..Default::default()
        });

    upstream_proto::InvokeResponse {
        success: result.error_code.is_none(),
        error: String::new(),
        biz_error,
        payload_json,
        upstream_meta: Some(proto_upstream_meta(meta, payload_validated_json)),
        internal_retries: 0,
        retry_reasons: Vec::new(),
    }
}

/// 解析调用载荷；直通模式下通过 `RawValue` 零 DOM 校验 JSON 对象，空串规范化为 `"{}"`。
fn prepare_invoke_payload(
    payload_json: &str,
    passthrough: bool,
) -> Result<(serde_json::Value, Option<String>), String> {
    if !passthrough {
        return parse_payload(payload_json).map(|v| (v, None));
    }
    let trimmed = payload_json.trim_ascii();
    if trimmed.is_empty() {
        return Ok((serde_json::Value::Null, Some("{}".to_string())));
    }
    let raw = serde_json::from_str::<&serde_json::value::RawValue>(trimmed)
        .map_err(|e| format!("invalid payload_json: {e}"))?;
    if raw.get().starts_with('{') {
        Ok((serde_json::Value::Null, Some(raw.get().to_owned())))
    } else {
        Ok((serde_json::Value::Null, None))
    }
}

/// 解析调用载荷；空串视为 `{}`。
fn parse_payload(payload_json: &str) -> Result<serde_json::Value, String> {
    if payload_json.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(payload_json).map_err(|e| format!("invalid payload_json: {e}"))
}

fn proto_upstream_meta(
    meta: mazbri_upstream_runtime::UpstreamMeta,
    payload_validated_json: bool,
) -> upstream_proto::InvokeUpstreamMeta {
    let upstream_wire_us = if meta.latency_us > 0 {
        meta.latency_us
    } else {
        meta.latency_ms.saturating_mul(1_000)
    };
    upstream_proto::InvokeUpstreamMeta {
        status: u32::from(meta.status),
        url: meta.url,
        adapter: meta.adapter,
        upstream_wire_ms: meta.latency_ms,
        upstream_request_id: meta.request_id,
        method: meta.method,
        path: meta.path,
        protocol: meta.protocol,
        upstream_wire_us,
        payload_validated_json,
    }
}

fn invoke_error(error: String) -> upstream_proto::InvokeResponse {
    upstream_proto::InvokeResponse {
        success: false,
        error,
        biz_error: None,
        payload_json: String::new(),
        upstream_meta: None,
        internal_retries: 0,
        retry_reasons: Vec::new(),
    }
}

/// 以网关传来的 trace 为父节点挂接 bypass 的服务端 span，并据此生成访问日志的链路 ID。
fn bypass_trace_context(req: &upstream_proto::InvokeRequest, span: &tracing::Span) -> TraceContext {
    let trace = req.trace.as_ref();
    let parent = trace.and_then(|t| remote_span_context(&t.trace_id, &t.span_id, t.sampled));
    let parent_span_id: Arc<str> = parent
        .as_ref()
        .map_or_else(|| Arc::from(""), |p| p.span_id().to_string().into());
    if let Some(parent) = parent {
        set_remote_parent(span, parent);
    }
    let request_id = trace
        .map(|t| t.request_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(req.request_id.as_str());
    TraceContext::for_span(request_id_or_new(request_id), span, parent_span_id)
}

/// `(error_code, error_class)` for the access log.
fn classify_bypass_outcome(
    error: &str,
    biz_code: Option<&str>,
    is_success: bool,
) -> (String, String) {
    if is_success {
        (String::new(), "ok".to_string())
    } else if let Some(code) = biz_code {
        (code.to_string(), "biz".to_string())
    } else if error.contains("SSRF") {
        ("SSRF_BLOCKED".to_string(), "ssrf".to_string())
    } else if error.contains("Token") || error.contains("Auth") {
        ("AUTH_ERROR".to_string(), "auth_token".to_string())
    } else if error.contains("CONFIG_CACHE") || error.contains("SPEC_INVALID") {
        ("CONFIG_ERROR".to_string(), "config".to_string())
    } else if error.contains("timeout") || error.contains("Timeout") {
        ("UPSTREAM_TIMEOUT".to_string(), "timeout".to_string())
    } else {
        ("UPSTREAM_ERROR".to_string(), "transport".to_string())
    }
}

/// 异步访问日志的轻量快照：不克隆请求载荷、全量配置或响应大报文。
struct BypassLogSnapshot {
    service_name: Arc<str>,
    user_agent: Arc<str>,
    trace_context: TraceContext,
    tenant_id: String,
    tenant_code: String,
    product_id: String,
    supplier_id: String,
    supplier_code: String,
    channel_id: String,
    channel_code: String,
    attempt_order: u32,
    request_bytes: u64,
    response_bytes: u64,
    spec_method_upper: Option<String>,
    route_template: String,
    response_success: bool,
    response_error: String,
    biz_error_code: Option<String>,
    upstream_meta: Option<upstream_proto::InvokeUpstreamMeta>,
    retry_reasons: Vec<String>,
    duration_us: u64,
}

impl BypassLogSnapshot {
    fn emit(&self) {
        self.emit_access();
    }

    fn emit_access(&self) {
        let meta = self.upstream_meta.as_ref();
        let adapter = meta
            .map(|m| m.adapter.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("http_json");
        let upstream_status = meta.map_or(0, |m| u16::saturating_from(m.status));
        let status_code = effective_bypass_http_status(
            upstream_status,
            self.response_success,
            self.biz_error_code.as_deref(),
        );
        let is_success = self.response_success && self.biz_error_code.is_none();
        let (error_code, error_class) = classify_bypass_outcome(
            &self.response_error,
            self.biz_error_code.as_deref(),
            is_success,
        );
        let error_stage: std::borrow::Cow<'static, str> = if is_success {
            std::borrow::Cow::Borrowed("")
        } else {
            std::borrow::Cow::Borrowed("upstream")
        };
        let outcome = classify_outcome(&error_code, &error_stage, status_code);
        let upstream_host = meta
            .filter(|_| upstream_status > 0)
            .and_then(|m| normalize_upstream_host(&m.url));
        let outbound = |f: fn(&upstream_proto::InvokeUpstreamMeta) -> &str| {
            meta.map(f).filter(|s| !s.is_empty()).map(str::to_string)
        };
        let upstream_wire_us = meta
            .map_or(0, |m| {
                if m.upstream_wire_us > 0 {
                    m.upstream_wire_us
                } else {
                    m.upstream_wire_ms.saturating_mul(1_000)
                }
            })
            .min(self.duration_us);
        let internal_us = self.duration_us.saturating_sub(upstream_wire_us);

        let event = AccessLogEvent::builder(self.service_name.as_ref().to_string())
            .message(format!("request_completed mode={adapter}"))
            .trace_context(&self.trace_context)
            .route(AccessRouteFields {
                tenant_id: non_empty_arc(&self.tenant_id),
                tenant_code: non_empty_arc(&self.tenant_code),
                product_id: non_empty_arc(&self.product_id),
                supplier_id: non_empty_arc(&self.supplier_id),
                supplier_code: non_empty_arc(&self.supplier_code),
                channel_id: non_empty_arc(&self.channel_id),
                channel_code: non_empty_arc(&self.channel_code),
                attempt_order: Some(self.attempt_order).filter(|n| *n > 0),
                api_key_id: None,
            })
            .http(AccessHttpFields {
                method: outbound(|m| m.method.as_str())
                    .or_else(|| self.spec_method_upper.clone())
                    .unwrap_or_default(),
                protocol: outbound(|m| m.protocol.as_str())
                    .map_or(std::borrow::Cow::Borrowed(""), std::borrow::Cow::Owned),
                host_header: None,
                path: outbound(|m| m.path.as_str()).unwrap_or_else(|| self.route_template.clone()),
                route_template: self.route_template.clone(),
                status_code,
                request_bytes: self.request_bytes,
                response_bytes: self.response_bytes,
                user_agent: non_empty(&self.user_agent),
            })
            .timing(AccessTimingFields {
                duration_us: self.duration_us,
                upstream_service_time_us: Some(upstream_wire_us),
                dependency_wait_us: 0,
                internal_us,
                post_response_us: 0,
            })
            .network(AccessNetworkFields {
                upstream_host,
                upstream_status_code: Some(upstream_status),
                client_ip: None,
                xff: None,
                cache_hit: false,
                fallback_used: false,
                retry_reasons: self.retry_reasons.clone(),
                upstream_request_id: outbound(|m| m.upstream_request_id.as_str()),
            })
            .upstream_meta(AccessUpstreamMetaFields {
                upstream_mode: std::borrow::Cow::Owned(adapter.to_string()),
                contract_id: std::borrow::Cow::Borrowed("BYPASS-HTTP-PROXY"),
            })
            .outcome(AccessOutcomeFields {
                error_code,
                error_stage,
                response_flags: std::borrow::Cow::Borrowed(outcome.response_flags),
                error_source: std::borrow::Cow::Borrowed(outcome.error_source.as_str()),
                error_class: std::borrow::Cow::Owned(error_class),
            })
            .build();
        emit_access_log("mazbri-bypass.access", &event);
    }
}

fn non_empty(value: &str) -> Option<String> {
    Some(value.to_string()).filter(|s| !s.is_empty())
}

fn non_empty_arc(value: &str) -> Option<Arc<str>> {
    (!value.is_empty()).then(|| Arc::from(value))
}

/// `CONFIG_CACHE_MISS` 只记内部事件（`SPAN_EVENT_TARGET`），不进访问日志。
fn emit_config_cache_miss(
    req: &upstream_proto::InvokeRequest,
    trace_context: &TraceContext,
    error: &str,
) {
    let kind = if error.contains("egress spec") {
        "egress"
    } else {
        "supplier"
    };
    tracing::info!(
        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
        event = "config_cache_miss",
        kind,
        request_id = %trace_context.request_id,
        trace_id = %trace_context.trace_id,
        channel_id = %req.channel_id,
        supplier_code = %req.supplier_code,
        "bypass.config_cache_miss"
    );
}

#[cfg(test)]
mod pipeline_key_tests {
    use mazbri_upstream_runtime::pipeline_keys_from_credentials;
    use std::collections::HashMap;

    #[test]
    fn bypass_injects_pipeline_keys_from_credentials() {
        let mut credentials = HashMap::new();
        credentials.insert("client_secret".into(), "unit-test-secret".into());
        credentials.insert(
            "crypto_data_key".into(),
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".into(),
        );
        let keys = pipeline_keys_from_credentials(&credentials);
        assert!(keys.mac.is_some());
        assert!(keys.data.is_some());
        // 确保 Debug 不泄露密钥材料
        let dbg = format!("{keys:?}");
        assert!(!dbg.contains("unit-test-secret"));
        assert!(!dbg.contains("00112233445566778899aabbccddeeff"));
    }
}

#[cfg(test)]
mod retry_passthrough_tests {
    use super::*;
    use mazbri_upstream_runtime::{AuthRejectTrigger, InvokeResult, RetryReason, UpstreamMeta};

    fn result(ok: bool) -> InvokeResult {
        InvokeResult {
            ok,
            latency_ms: 1,
            stages: Vec::new(),
            payload: None,
            raw_payload_json: None,
            biz_error: None,
            error_code: (!ok).then(|| "UPSTREAM_AUTH_REJECTED".into()),
            error_message: None,
            upstream_meta: None,
            token: None,
            response: None,
            internal_retries: 1,
            retry_reasons: vec![RetryReason::AuthRejected(AuthRejectTrigger::JsonRpcCode(
                -32001,
            ))],
            retry_skipped: None,
            stage_timings: Vec::new(),
        }
    }

    #[test]
    fn success_path_carries_internal_retries() {
        let r = result(true);
        let retries = InternalRetries::of(&r);
        let resp = retries.attach(invoke_success(r, "jsonrpc", 0.01));
        assert!(resp.success);
        assert_eq!(resp.internal_retries, 1);
        assert_eq!(resp.retry_reasons, vec!["auth_rejected:jsonrpc_code"]);
    }

    #[test]
    fn failure_path_carries_internal_retries() {
        let r = result(false);
        let resp = InternalRetries::of(&r).attach(invoke_failure(
            "UPSTREAM_AUTH_REJECTED",
            "upstream rejected credentials".into(),
            "jsonrpc",
            0.01,
        ));
        assert!(!resp.success);
        assert!(
            resp.error.starts_with(UPSTREAM_AUTH_REJECTED_PREFIX),
            "{}",
            resp.error
        );
        assert_eq!(resp.internal_retries, 1);
        assert_eq!(resp.retry_reasons, vec!["auth_rejected:jsonrpc_code"]);
    }

    #[test]
    fn invoke_success_prefers_raw_payload_json_and_preserves_wire_us() {
        let mut r = result(true);
        r.raw_payload_json = Some(r#"{"fast":true}"#.into());
        r.upstream_meta = Some(UpstreamMeta {
            status: 200,
            adapter: "http_json".into(),
            latency_ms: 0,
            latency_us: 450,
            ..Default::default()
        });
        let resp = invoke_success(r, "http_json", 0.001);
        assert_eq!(resp.payload_json, r#"{"fast":true}"#);
        let meta = resp.upstream_meta.expect("meta");
        assert_eq!(meta.upstream_wire_ms, 0);
        assert_eq!(meta.upstream_wire_us, 450);
    }

    #[test]
    fn finalize_failure_preserves_upstream_wire_us_even_without_http_status() {
        let mut r = result(false);
        r.error_code = Some("UPSTREAM_TIMEOUT".into());
        r.error_message = Some("timed out".into());
        r.upstream_meta = Some(UpstreamMeta {
            status: 0,
            adapter: "http_json".into(),
            latency_ms: 300,
            latency_us: 300_450,
            ..Default::default()
        });
        let resp = super::finalize_invoke_response(r, "http_json", 0.301);
        assert!(!resp.success);
        let meta = resp
            .upstream_meta
            .expect("timeout failure with wire time must keep upstream_meta");
        assert_eq!(meta.status, 0);
        assert_eq!(meta.upstream_wire_us, 300_450);
    }

    #[tokio::test]
    async fn config_cache_hits_by_hash_without_recomputing_and_rejects_initial_mismatch() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/mazbri")
            .expect("lazy pool");
        let client = Arc::new(reqwest::Client::new());
        let svc = MazbriBypassServiceImpl::new(
            client,
            SsrfChecker::with_allow_private(true),
            "mazbri-bypass",
            Arc::new(pool),
        );

        let supplier_json = r#"{"timeouts":{"total_ms":5000}}"#;
        let valid_hash = hash_config_json(supplier_json);
        assert!(
            svc.resolve_supplier_config(
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-1",
                "deadbeef",
                supplier_json
            )
            .is_err(),
            "mismatched hash on uncached insert must fail"
        );
        assert!(
            svc.resolve_supplier_config(SECRET_OWNER_KIND_SUPPLIER, "", &valid_hash, supplier_json)
                .is_err(),
            "blank owner_id must fail"
        );
        let first = svc
            .resolve_supplier_config(
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-1",
                &valid_hash,
                supplier_json,
            )
            .expect("valid insert")
            .expect("some config");
        let second = svc
            .resolve_supplier_config(
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-1",
                &valid_hash.to_ascii_uppercase(),
                supplier_json,
            )
            .expect("cached hit")
            .expect("some config");
        assert!(Arc::ptr_eq(&first.config, &second.config));

        drain_pending_logs(Duration::from_millis(50)).await;
    }

    fn install_test_bypass_keyring() -> Arc<mazbri_core::RootMaterialKeyring> {
        let kr = mazbri_core::RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x42u8; 32])],
        )
        .expect("keyring");
        mazbri_core::install_root_material_keyring(kr)
    }

    fn test_bypass_service() -> MazbriBypassServiceImpl {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/mazbri")
            .expect("lazy pool");
        let client = Arc::new(reqwest::Client::new());
        MazbriBypassServiceImpl::new(
            client,
            SsrfChecker::with_allow_private(true),
            "mazbri-bypass",
            Arc::new(pool),
        )
    }

    fn encrypted_egress_for_owner(
        kr: &mazbri_core::RootMaterialKeyring,
        owner_kind: &str,
        owner_id: &str,
    ) -> (String, String) {
        let egress_val = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "GET", "path": "/health", "body_encoding": "none"},
            "tls": {
                "client_cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "client_key": "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----"
            }
        });
        let encrypted = parse_and_validate_egress(&egress_val)
            .expect("valid egress")
            .encrypt_secrets_for_storage(kr, owner_kind, owner_id)
            .expect("encrypt egress");
        let json = serde_json::to_string(&encrypted).expect("serialize egress");
        let hash = hash_egress_spec_json(&json);
        (hash, json)
    }

    #[tokio::test]
    async fn per_row_aad_decrypts_for_matching_owner_and_isolates_cache_across_owners() {
        let kr = install_test_bypass_keyring();
        let svc = test_bypass_service();

        let supplier_cfg: SupplierConfig = serde_json::from_value(serde_json::json!({
            "auth_flow": {
                "enabled": true,
                "credentials": { "api_key": "supplier-a-secret" }
            }
        }))
        .expect("supplier cfg");
        let encrypted_supplier = supplier_cfg
            .encrypt_credentials_for_storage(&kr, SECRET_OWNER_KIND_SUPPLIER, "sup-a")
            .expect("encrypt supplier");
        let supplier_json = serde_json::to_string(&encrypted_supplier).expect("serialize supplier");
        let supplier_hash = hash_config_json(&supplier_json);

        assert!(
            svc.resolve_supplier_config(
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-b",
                &supplier_hash,
                &supplier_json,
            )
            .is_err()
        );
        let resolved_sup = svc
            .resolve_supplier_config(
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-a",
                &supplier_hash,
                &supplier_json,
            )
            .expect("matching supplier owner decrypts")
            .expect("some config");
        assert_eq!(
            resolved_sup.credentials.get("api_key").map(String::as_str),
            Some("supplier-a-secret")
        );
        let cross_owner_err = svc
            .resolve_supplier_config(SECRET_OWNER_KIND_SUPPLIER, "sup-b", &supplier_hash, "")
            .err()
            .expect("different owner must not hit cached entry");
        assert!(cross_owner_err.starts_with(CONFIG_CACHE_MISS_PREFIX));

        let (egress_hash, egress_json) =
            encrypted_egress_for_owner(&kr, SECRET_OWNER_KIND_CHANNEL, "ch-a");
        assert!(
            svc.resolve_egress_spec(
                SECRET_OWNER_KIND_CHANNEL,
                "ch-b",
                &egress_hash,
                &egress_json
            )
            .is_err()
        );
        let resolved_egress = svc
            .resolve_egress_spec(
                SECRET_OWNER_KIND_CHANNEL,
                "ch-a",
                &egress_hash,
                &egress_json,
            )
            .expect("matching channel owner decrypts");
        assert_eq!(
            resolved_egress
                .tls
                .as_ref()
                .and_then(|t| t.client_key.as_deref()),
            Some("-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----")
        );
        let cross_egress_err = svc
            .resolve_egress_spec(SECRET_OWNER_KIND_CHANNEL, "ch-b", &egress_hash, "")
            .expect_err("different channel must not hit cached entry");
        assert!(cross_egress_err.starts_with(CONFIG_CACHE_MISS_PREFIX));

        drain_pending_logs(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn blank_owner_ids_and_probe_owner_mismatch_return_clean_errors() {
        let kr = install_test_bypass_keyring();
        let svc = test_bypass_service();
        let (egress_hash, egress_json) =
            encrypted_egress_for_owner(&kr, SECRET_OWNER_KIND_CHANNEL, "ch-a");

        let blank_sup = svc
            .execute_invoke(upstream_proto::InvokeRequest {
                channel_id: "ch-a".into(),
                ..Default::default()
            })
            .await;
        assert!(!blank_sup.success);
        assert!(blank_sup.error.contains("supplier_id"));

        let blank_ch = svc
            .execute_invoke(upstream_proto::InvokeRequest {
                supplier_id: "sup-a".into(),
                ..Default::default()
            })
            .await;
        assert!(!blank_ch.success);
        assert!(blank_ch.error.contains("channel_id"));

        let warmup_blank = svc
            .warmup(Request::new(upstream_proto::WarmupRequest {
                channels: vec![upstream_proto::WarmupChannelItem {
                    channel_id: "ch-a".into(),
                    ..Default::default()
                }],
                timeout_ms: 5_000,
                skip_instance_ids: Vec::new(),
            }))
            .await
            .into_inner();
        assert_eq!(warmup_blank.failed, 1);
        assert!(warmup_blank.results[0].error.contains("supplier_id"));

        let probe_mismatch = svc
            .execute_probe_invoke(ProbeInvokeRequest {
                product_id: "p".into(),
                tenant_id: "t".into(),
                channel_id: "ch-a".into(),
                request_id: "r".into(),
                trace: mazbri_upstream_contracts::mgmt_probe::ProbeTrace {
                    request_id: "r".into(),
                    trace_id: "tr".into(),
                    span_id: "sp".into(),
                    parent_span_id: String::new(),
                    sampled: true,
                },
                timeout_ms: 1_000,
                payload_json: "{}".into(),
                egress_spec_hash: egress_hash,
                egress_spec_json: egress_json,
                supplier_id: "sup-a".into(),
                supplier_code: "SUP".into(),
                supplier_config_hash: String::new(),
                supplier_config_json: String::new(),
                attempt_order: 1,
                tenant_code: String::new(),
                channel_code: String::new(),
                supplier_secret_owner_kind: mazbri_core::SECRET_OWNER_KIND_DRAFT.into(),
                supplier_secret_owner_id: "draft-99".into(),
                egress_secret_owner_kind: mazbri_core::SECRET_OWNER_KIND_DRAFT.into(),
                egress_secret_owner_id: "draft-99".into(),
            })
            .await;
        assert!(!probe_mismatch.success);
        assert!(
            probe_mismatch
                .error
                .contains("decrypt egress secrets failed")
        );

        drain_pending_logs(Duration::from_millis(50)).await;
    }

    #[test]
    fn artifact_decode_rejects_corrupt_fds_and_skips_non_fds() {
        let wsdl = super::decode_cached_artifact("wsdl", Arc::from(b"<definitions/>".as_slice()))
            .expect("non-fds artifact skips descriptor decode");
        assert!(wsdl.descriptor_pool.is_none());
        assert_eq!(super::artifact_cache_weight(&wsdl), 14);

        let err = super::decode_cached_artifact("fds", Arc::from(b"\xff\xffnot-a-fds".as_slice()))
            .err()
            .expect("corrupt fds must fail instead of caching None");
        assert!(err.starts_with("ARTIFACT_DECODE_FAILED:"));
    }

    #[test]
    fn t5_1_invoke_success_sets_payload_validated_json_strictly() {
        let mut with_raw = result(true);
        with_raw.raw_payload_json = Some(r#"{"a":1}"#.to_string());
        let r1 = super::invoke_success(with_raw, "http_json", 0.01);
        assert!(r1.upstream_meta.expect("meta").payload_validated_json);

        let mut with_val = result(true);
        with_val.payload = Some(serde_json::json!({"b": 2}));
        let r2 = super::invoke_success(with_val, "http_json", 0.01);
        assert!(r2.upstream_meta.expect("meta").payload_validated_json);

        let mut with_blank = result(true);
        with_blank.raw_payload_json = Some("  \n ".to_string());
        let r3 = super::invoke_success(with_blank, "http_json", 0.01);
        assert!(!r3.upstream_meta.expect("meta").payload_validated_json);

        let empty = result(true);
        let r4 = super::invoke_success(empty, "http_json", 0.01);
        assert!(!r4.upstream_meta.expect("meta").payload_validated_json);

        let err = super::invoke_error("boom".to_string());
        assert!(err.upstream_meta.is_none());
    }

    #[test]
    fn prepare_invoke_payload_passthrough_avoids_dom_and_normalizes_empty() {
        let (val_empty, raw_empty) =
            super::prepare_invoke_payload("   \n ", true).expect("empty passthrough");
        assert!(val_empty.is_null());
        assert_eq!(raw_empty.as_deref(), Some("{}"));

        let (val_obj, raw_obj) =
            super::prepare_invoke_payload(r#"  {"b":1,"a":2}  "#, true).expect("object");
        assert!(val_obj.is_null());
        assert_eq!(raw_obj.as_deref(), Some(r#"{"b":1,"a":2}"#));

        let (val_arr, raw_arr) =
            super::prepare_invoke_payload("[1,2]", true).expect("valid array syntax");
        assert!(val_arr.is_null());
        assert!(raw_arr.is_none());

        let err = super::prepare_invoke_payload("{broken", true).expect_err("invalid json");
        assert!(err.starts_with("invalid payload_json:"));
    }

    #[test]
    fn local_biz_error_preserves_zero_upstream_status_and_maps_413_400() {
        let mut too_large = result(false);
        too_large.error_code = None;
        too_large.error_message = None;
        too_large.biz_error = Some(mazbri_upstream_runtime::BizError {
            code: "PAYLOAD_TOO_LARGE".into(),
            message: "exceeds 1 MiB".into(),
            details: None,
        });
        too_large.upstream_meta = Some(mazbri_upstream_runtime::UpstreamMeta {
            status: 0,
            adapter: "http_json".into(),
            ..Default::default()
        });
        let resp = super::invoke_success(too_large, "http_json", 0.001);
        assert!(resp.success);
        assert_eq!(resp.upstream_meta.expect("meta").status, 0);
        assert_eq!(
            super::effective_bypass_http_status(0, true, Some("PAYLOAD_TOO_LARGE")),
            413
        );
        assert_eq!(
            super::effective_bypass_http_status(0, true, Some("INVALID_MULTIPART_PAYLOAD")),
            400
        );
        assert_eq!(super::effective_bypass_http_status(0, false, None), 502);
        assert_eq!(super::effective_bypass_http_status(0, true, None), 200);
        assert_eq!(super::effective_bypass_http_status(503, false, None), 503);
    }

    #[tokio::test]
    async fn artifact_warmup_normalizes_uuid_key_enforces_budget_and_skips_corrupt_fds() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/mazbri")
            .expect("lazy pool");
        let client = Arc::new(reqwest::Client::new());
        let svc = MazbriBypassServiceImpl::new(
            client,
            SsrfChecker::with_allow_private(true),
            "mazbri-bypass",
            Arc::new(pool),
        );

        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let id3 = Uuid::new_v4();
        let rows = vec![
            (id1, "wsdl".to_string(), vec![b'a'; 10]),
            (id2, "fds".to_string(), b"\xff\xffcorrupt".to_vec()),
            (id3, "wsdl".to_string(), vec![b'c'; 20]),
        ];
        // id1 weight=10, id2 fds weight=2*9=18 (total 28 <= 30), id3 weight=20 -> 48 > 30 skipped.
        let (selected, skipped) = super::select_artifacts_within_budget(rows, 30);
        assert_eq!(selected.len(), 2);
        assert_eq!(skipped, 1);

        let shutdown = mazbri_service::CancellationToken::new();
        let (loaded, failed, weighted) = svc.load_warmup_artifacts(selected, &shutdown).await;
        assert_eq!(loaded, 1);
        assert_eq!(failed, 1);
        assert_eq!(weighted, 10);

        // Non-canonical uppercase & simple (no-hyphen) UUID lookups must hit warmed cache without DB.
        let upper = id1.to_string().to_ascii_uppercase();
        let simple = id1.simple().to_string();
        assert!(
            svc.load_artifact(&upper)
                .await
                .expect("hit upper")
                .is_some()
        );
        assert!(
            svc.load_artifact(&simple)
                .await
                .expect("hit simple")
                .is_some()
        );

        drain_pending_logs(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn warmup_short_circuits_when_instance_id_is_in_skip_list() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/mazbri")
            .expect("lazy pool");
        let client = Arc::new(reqwest::Client::new());
        let svc = MazbriBypassServiceImpl::new(
            client,
            SsrfChecker::with_allow_private(true),
            "mazbri-bypass",
            Arc::new(pool),
        );

        let first = svc
            .warmup(Request::new(upstream_proto::WarmupRequest {
                channels: Vec::new(),
                timeout_ms: 5_000,
                skip_instance_ids: Vec::new(),
            }))
            .await
            .into_inner();
        assert!(!first.already_warmed);
        assert_ne!(first.instance_id, "");

        let second = svc
            .warmup(Request::new(upstream_proto::WarmupRequest {
                channels: vec![upstream_proto::WarmupChannelItem {
                    channel_id: "ch-1".to_string(),
                    ..Default::default()
                }],
                timeout_ms: 5_000,
                skip_instance_ids: vec![first.instance_id.clone()],
            }))
            .await
            .into_inner();
        assert!(second.already_warmed);
        assert_eq!(second.instance_id, first.instance_id);
        assert_eq!(second.total, 1);
        assert_eq!(second.results.len(), 0);

        drain_pending_logs(Duration::from_millis(50)).await;
    }
}
