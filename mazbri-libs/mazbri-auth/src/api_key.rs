use super::{AuthResult, AuthServiceConfig, error::AuthError};
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

const MAX_BUFFER_SIZE: usize = 10_000;
/// Cap validation-cache entries so RSS cannot grow unbounded with unique keys.
const DEFAULT_MAX_VALIDATION_CACHE_ENTRIES: usize = 10_000;
/// Max wait time to acquire an Argon2 verification concurrency slot before returning 503.
const ARGON2_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(1000);
/// Cap distinct in-flight API keys in single-flight map to prevent memory `DoS`.
const MAX_INFLIGHT_VALIDATIONS: usize = 2048;
/// Cap concurrent waiters queued on the Argon2 semaphore before fast-failing with 503.
const MAX_ARGON2_WAITERS: usize = 128;

fn default_argon2_concurrency() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .saturating_mul(2)
        .max(2)
}

/// Build a cache key that does **not** store the raw API key secret.
/// Format: `{prefix}:{sha256_hex(full_key)}` — stable, fixed-size secret material.
fn validation_cache_key(api_key: &str, prefix: &str) -> String {
    let digest = Sha256::digest(api_key.as_bytes());
    format!("{prefix}:{}", hex::encode(digest))
}

fn effective_expires_at(
    credential_exp: Option<chrono::DateTime<chrono::Utc>>,
    api_key_exp: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    match (credential_exp, api_key_exp) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn try_reserve_slot(counter: &AtomicUsize, limit: usize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= limit {
            return false;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

#[derive(Debug, Clone)]
enum SharedValidateError {
    InvalidApiKeyFormat(String),
    ApiKeyNotFound(String),
    ApiKeyDisabled(String),
    ApiKeyExpired(String),
    ServiceUnavailable(String),
    Database(String),
    Internal(String),
}

impl From<&AuthError> for SharedValidateError {
    fn from(err: &AuthError) -> Self {
        match err {
            AuthError::InvalidApiKeyFormat(m) => Self::InvalidApiKeyFormat(m.clone()),
            AuthError::ApiKeyNotFound(m) => Self::ApiKeyNotFound(m.clone()),
            AuthError::ApiKeyDisabled(m) => Self::ApiKeyDisabled(m.clone()),
            AuthError::ApiKeyExpired(m) => Self::ApiKeyExpired(m.clone()),
            AuthError::Core(core) => match core {
                mazbri_core::CoreError::ServiceUnavailable { service } => {
                    Self::ServiceUnavailable(service.clone())
                }
                mazbri_core::CoreError::Database(db_err) => Self::Database(db_err.to_string()),
                other => Self::Internal(other.to_string()),
            },
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<SharedValidateError> for AuthError {
    fn from(err: SharedValidateError) -> Self {
        match err {
            SharedValidateError::InvalidApiKeyFormat(m) => Self::InvalidApiKeyFormat(m),
            SharedValidateError::ApiKeyNotFound(m) => Self::ApiKeyNotFound(m),
            SharedValidateError::ApiKeyDisabled(m) => Self::ApiKeyDisabled(m),
            SharedValidateError::ApiKeyExpired(m) => Self::ApiKeyExpired(m),
            SharedValidateError::ServiceUnavailable(service) => {
                Self::Core(mazbri_core::CoreError::service_unavailable(service))
            }
            SharedValidateError::Database(msg) => {
                Self::Core(mazbri_core::CoreError::Database(sqlx::Error::Protocol(msg)))
            }
            SharedValidateError::Internal(msg) => Self::Core(mazbri_core::CoreError::Internal(msg)),
        }
    }
}

type SharedValidateResult = Result<ApiKeyAuth, SharedValidateError>;

struct InflightLeaderGuard {
    inflight: Arc<DashMap<String, watch::Sender<Option<SharedValidateResult>>>>,
    inflight_count: Arc<AtomicUsize>,
    key: String,
    tx: watch::Sender<Option<SharedValidateResult>>,
}

impl Drop for InflightLeaderGuard {
    fn drop(&mut self) {
        let _ = self
            .inflight
            .remove_if(&self.key, |_, existing| existing.same_channel(&self.tx));
        self.inflight_count.fetch_sub(1, Ordering::AcqRel);
    }
}

enum InflightSlot {
    Leader(InflightLeaderGuard),
    Follower(watch::Receiver<Option<SharedValidateResult>>),
}

struct AtomicSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for AtomicSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct LastUsedBatchWriter {
    buffer: Arc<DashMap<Uuid, std::time::SystemTime>>,
    db: Arc<PgPool>,
    cancel_token: CancellationToken,
    /// Join handle is set once at construction and taken once at shutdown.
    /// `std::sync::Mutex` with **instantaneous** critical sections only (no `.await`
    /// while held). Not on the validate hot path.
    flush_task_handle: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Clone for LastUsedBatchWriter {
    fn clone(&self) -> Self {
        Self {
            buffer: Arc::clone(&self.buffer),
            db: Arc::clone(&self.db),
            cancel_token: self.cancel_token.clone(),
            flush_task_handle: Arc::clone(&self.flush_task_handle),
        }
    }
}

impl LastUsedBatchWriter {
    pub fn new(db: Arc<PgPool>) -> Self {
        let cancel_token = CancellationToken::new();
        let buffer = Arc::new(DashMap::new());
        let buffer_task = Arc::clone(&buffer);
        let db_task = Arc::clone(&db);
        let cancel = cancel_token.clone();
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = interval.tick() => { Self::flush(&buffer_task, &db_task).await; }
                    () = cancel.cancelled() => {
                        debug!("LastUsedBatchWriter shutdown signal received, performing final flush");
                        Self::flush(&buffer_task, &db_task).await;
                        break;
                    }
                }
            }
        });
        Self {
            buffer,
            db,
            cancel_token,
            flush_task_handle: Arc::new(std::sync::Mutex::new(Some(handle))),
        }
    }

    pub fn record(&self, credential_id: Uuid) {
        if self.buffer.len() >= MAX_BUFFER_SIZE {
            crate::metrics::API_KEY_LAST_USED_DROPPED_TOTAL.inc();
            warn!(
                buffer_size = self.buffer.len(),
                "LastUsedBatchWriter buffer at capacity, dropping record"
            );
            return;
        }
        self.buffer
            .insert(credential_id, std::time::SystemTime::now());
    }

    pub async fn shutdown(&self) {
        self.cancel_token.cancel();
        let handle = {
            // Instant critical section: take handle, drop guard, then await.
            let mut guard = self
                .flush_task_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    async fn flush(buffer: &DashMap<Uuid, std::time::SystemTime>, db: &PgPool) {
        let mut ids = HashSet::new();
        for entry in buffer {
            ids.insert(*entry.key());
        }
        if ids.is_empty() {
            return;
        }
        let ids: Vec<Uuid> = ids.into_iter().collect();
        match sqlx::query("UPDATE auth_credentials SET last_used_at = NOW() WHERE id = ANY($1)")
            .bind(&ids)
            .execute(db)
            .await
        {
            Ok(result) => {
                debug!(
                    updated = % result.rows_affected(), buffered = ids.len(),
                    "Flushed last_used_at batch"
                );
                for id in &ids {
                    buffer.remove(id);
                }
            }
            Err(e) => {
                warn!(
                    error = % e, entry_count = ids.len(),
                    "Failed to flush last_used_at batch, entries retained for retry"
                );
            }
        }
    }
}

#[derive(Clone)]
pub struct ApiKeyValidator {
    db: Arc<PgPool>,
    config: Arc<AuthServiceConfig>,
    last_used_writer: LastUsedBatchWriter,
    /// Keys are `prefix:sha256(full_key)` — never the raw secret (legacy Argon2 path only).
    validation_cache: moka::sync::Cache<String, CachedApiKeyAuth>,
    /// Bounded prefix-indexed cache of active pre-parsed `$hmac-sha256$` credential summaries.
    credential_cache: moka::sync::Cache<String, CachedCredentialBucket>,
    credential_cache_max_entries: usize,
    cred_epoch_seq: Arc<AtomicU64>,
    min_valid_cred_epoch: Arc<AtomicU64>,
    warm_lock: Arc<tokio::sync::Mutex<()>>,
    jitter_hasher: Arc<std::collections::hash_map::RandomState>,
    /// Bounded single-flight map coalescing concurrent validations for the same key.
    inflight: Arc<DashMap<String, watch::Sender<Option<SharedValidateResult>>>>,
    inflight_count: Arc<AtomicUsize>,
    max_inflight_validations: usize,
    /// Bounded concurrency gate for CPU/memory-intensive Argon2 verification tasks.
    argon2_semaphore: Arc<Semaphore>,
    argon2_waiters: Arc<AtomicUsize>,
    max_argon2_waiters: usize,
    argon2_acquire_timeout: Duration,
}

#[derive(Debug, Clone)]
struct CachedApiKeyAuth {
    auth: ApiKeyAuth,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct CachedHmacCredential {
    credential_id: Uuid,
    tenant_id: Uuid,
    key_version: Box<str>,
    expected_mac: [u8; 32],
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    scopes: Arc<[String]>,
}

#[derive(Debug, Clone)]
struct CachedCredentialBucket {
    entries: Arc<[CachedHmacCredential]>,
    fresh_until: Instant,
    epoch: u64,
}

struct WarmCredentialRow {
    credential_id: Uuid,
    tenant_id: Uuid,
    prefix: String,
    credential_secret_hash: String,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    api_key_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    scopes: Vec<String>,
}

struct DbApiKeyRow {
    credential_id: Uuid,
    tenant_id: Uuid,
    credential_secret_hash: String,
    is_active: bool,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    api_key_active: bool,
    is_revoked: bool,
    api_key_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    scopes: Vec<String>,
}

impl ApiKeyValidator {
    #[must_use]
    pub fn new(db: Arc<PgPool>, config: Arc<AuthServiceConfig>) -> Self {
        let last_used_writer = LastUsedBatchWriter::new(db.clone());
        let max_entries = if config.validation_cache_max_entries == 0 {
            DEFAULT_MAX_VALIDATION_CACHE_ENTRIES
        } else {
            config.validation_cache_max_entries
        };
        let ttl = Duration::from_secs(config.validation_cache_ttl_secs.max(1));
        let validation_cache = moka::sync::Cache::builder()
            .max_capacity(max_entries as u64)
            .time_to_live(ttl)
            .build();
        let credential_cache = moka::sync::Cache::builder()
            .max_capacity(max_entries as u64)
            .build();
        let argon2_concurrency = if config.argon2_max_concurrency > 0 {
            config.argon2_max_concurrency
        } else {
            default_argon2_concurrency()
        };
        info!(
            argon2_concurrency,
            validation_cache_ttl_secs = config.validation_cache_ttl_secs,
            validation_cache_max_entries = max_entries,
            "API key validator initialized"
        );
        Self {
            db,
            config,
            last_used_writer,
            validation_cache,
            credential_cache,
            credential_cache_max_entries: max_entries,
            cred_epoch_seq: Arc::new(AtomicU64::new(1)),
            min_valid_cred_epoch: Arc::new(AtomicU64::new(1)),
            warm_lock: Arc::new(tokio::sync::Mutex::new(())),
            jitter_hasher: Arc::new(std::collections::hash_map::RandomState::new()),
            inflight: Arc::new(DashMap::new()),
            inflight_count: Arc::new(AtomicUsize::new(0)),
            max_inflight_validations: MAX_INFLIGHT_VALIDATIONS,
            argon2_semaphore: Arc::new(Semaphore::new(argon2_concurrency)),
            argon2_waiters: Arc::new(AtomicUsize::new(0)),
            max_argon2_waiters: MAX_ARGON2_WAITERS,
            argon2_acquire_timeout: ARGON2_ACQUIRE_TIMEOUT,
        }
    }

    fn jittered_credential_ttl(&self, prefix: &str) -> Duration {
        use std::hash::BuildHasher as _;
        let base = Duration::from_secs(self.config.validation_cache_ttl_secs);
        let base_ms = mazbri_core::num::millis_u64(base);
        if base_ms < 20 {
            return base;
        }
        // Deterministic per-process, per-prefix ±15% jitter (85%..=115% of base TTL).
        let hash = self.jitter_hasher.hash_one(prefix);
        let pct = 85 + (hash % 31);
        let jittered_ms = base_ms.saturating_mul(pct) / 100;
        Duration::from_millis(jittered_ms.max(1))
    }

    /// 批量预热并原地刷新活跃未过期 `$hmac-sha256$` API Key 凭证摘要（双代际围栏 + 陈旧驱逐）。
    ///
    /// # Errors
    ///
    /// 数据库查询或行解码失败时返回错误消息。
    pub async fn warm_credentials(&self) -> Result<usize, String> {
        let db = Arc::clone(&self.db);
        self.warm_credentials_with_fetcher(move |limit| {
            let db = Arc::clone(&db);
            async move {
                let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
                let rows = sqlx::query(
                    r"
                    SELECT ac.id, ac.tenant_id, ac.credential_id AS prefix,
                           ac.credential_secret_hash, ac.expires_at,
                           ak.expires_at AS api_key_expires_at, ak.scopes
                    FROM auth_credentials ac
                    INNER JOIN api_keys ak ON ak.credential_id = ac.id
                    WHERE ac.credential_type = 'api_key'
                      AND ac.is_active = true
                      AND ak.is_active = true
                      AND ak.is_revoked = false
                      AND (ac.expires_at IS NULL OR ac.expires_at > NOW())
                      AND (ak.expires_at IS NULL OR ak.expires_at > NOW())
                    ORDER BY ac.last_used_at DESC NULLS LAST, ac.created_at DESC
                    LIMIT $1
                    ",
                )
                .bind(limit_i64)
                .fetch_all(&*db)
                .await
                .map_err(|e| format!("warm_credentials query failed: {e}"))?;

                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    out.push(WarmCredentialRow {
                        credential_id: row
                            .try_get("id")
                            .map_err(|e| format!("decode credential id: {e}"))?,
                        tenant_id: row
                            .try_get("tenant_id")
                            .map_err(|e| format!("decode tenant_id: {e}"))?,
                        prefix: row
                            .try_get("prefix")
                            .map_err(|e| format!("decode prefix: {e}"))?,
                        credential_secret_hash: row
                            .try_get("credential_secret_hash")
                            .map_err(|e| format!("decode credential_secret_hash: {e}"))?,
                        expires_at: row
                            .try_get("expires_at")
                            .map_err(|e| format!("decode expires_at: {e}"))?,
                        api_key_expires_at: row
                            .try_get("api_key_expires_at")
                            .map_err(|e| format!("decode api_key_expires_at: {e}"))?,
                        scopes: row
                            .try_get("scopes")
                            .map_err(|e| format!("decode scopes: {e}"))?,
                    });
                }
                Ok(out)
            }
        })
        .await
    }

    async fn warm_credentials_with_fetcher<F, Fut>(&self, fetcher: F) -> Result<usize, String>
    where
        F: FnOnce(usize) -> Fut,
        Fut: Future<Output = Result<Vec<WarmCredentialRow>, String>>,
    {
        if self.config.validation_cache_ttl_secs == 0 {
            return Ok(0);
        }
        let _warm_guard = self.warm_lock.lock().await;
        let warm_start_epoch = self.cred_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;

        let rows = fetcher(self.credential_cache_max_entries).await?;
        if rows.len() >= self.credential_cache_max_entries {
            warn!(
                loaded_rows = rows.len(),
                max_entries = self.credential_cache_max_entries,
                "API key credential warmup reached max_entries limit; tail credentials will fall back to read-through"
            );
        }

        if warm_start_epoch < self.min_valid_cred_epoch.load(Ordering::Acquire) {
            return Ok(0);
        }

        let warm_commit_epoch = self.cred_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut cur_min = self.min_valid_cred_epoch.load(Ordering::Acquire);
        loop {
            if cur_min > warm_start_epoch {
                return Ok(0);
            }
            match self.min_valid_cred_epoch.compare_exchange_weak(
                cur_min,
                warm_commit_epoch,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur_min = actual,
            }
        }

        let grouped = group_warm_hmac_rows(rows);

        let mut loaded_prefixes = HashSet::with_capacity(grouped.len());
        let mut loaded_count = 0usize;
        for (prefix, maybe_entries) in grouped {
            let Some(entries) = maybe_entries else {
                continue;
            };
            if entries.is_empty() {
                continue;
            }
            if self.min_valid_cred_epoch.load(Ordering::Acquire) != warm_commit_epoch {
                return Ok(loaded_count);
            }
            loaded_prefixes.insert(prefix.clone());
            if self
                .credential_cache
                .get(&prefix)
                .is_none_or(|b| b.epoch < warm_commit_epoch)
            {
                let fresh_until = Instant::now() + self.jittered_credential_ttl(&prefix);
                loaded_count += entries.len();
                self.credential_cache.insert(
                    prefix,
                    CachedCredentialBucket {
                        entries: Arc::from(entries),
                        fresh_until,
                        epoch: warm_commit_epoch,
                    },
                );
            }
        }

        let stale_prefixes: Vec<String> = self
            .credential_cache
            .iter()
            .filter_map(|(cached_prefix, bucket)| {
                (!loaded_prefixes.contains(cached_prefix.as_ref())
                    && bucket.epoch < warm_commit_epoch)
                    .then(|| (*cached_prefix).clone())
            })
            .collect();
        for stale_prefix in stale_prefixes {
            if self
                .credential_cache
                .get(&stale_prefix)
                .is_some_and(|b| b.epoch < warm_commit_epoch)
            {
                self.credential_cache.invalidate(&stale_prefix);
            }
        }

        Ok(loaded_count)
    }

    async fn verify_argon2_bounded(
        &self,
        hash_bytes: Vec<u8>,
        phc_hash: String,
    ) -> AuthResult<Result<(), AuthError>> {
        if !try_reserve_slot(&self.argon2_waiters, self.max_argon2_waiters) {
            warn!(
                waiters = self.argon2_waiters.load(Ordering::Relaxed),
                limit = self.max_argon2_waiters,
                "API key Argon2 waiter queue limit reached"
            );
            return Err(AuthError::Core(
                mazbri_core::CoreError::service_unavailable("auth-argon2-verifier"),
            ));
        }
        let waiter_guard = AtomicSlotGuard {
            counter: Arc::clone(&self.argon2_waiters),
        };

        let permit = tokio::time::timeout(
            self.argon2_acquire_timeout,
            Arc::clone(&self.argon2_semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| {
            warn!("API key Argon2 verification backpressure limit reached");
            AuthError::Core(mazbri_core::CoreError::service_unavailable(
                "auth-argon2-verifier",
            ))
        })?
        .map_err(|_| {
            AuthError::Core(mazbri_core::CoreError::service_unavailable(
                "auth-argon2-verifier",
            ))
        })?;
        drop(waiter_guard);

        let verify_result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            crate::constant_time_argon2_verify(&hash_bytes, &phc_hash)
        })
        .await
        .map_err(|e| {
            AuthError::Core(mazbri_core::CoreError::Internal(format!(
                "API key verify task failed: {e}"
            )))
        })?;
        Ok(verify_result)
    }

    fn acquire_inflight_slot(&self, cache_key: &str) -> AuthResult<InflightSlot> {
        match self.inflight.entry(cache_key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(entry) => {
                Ok(InflightSlot::Follower(entry.get().subscribe()))
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                if !try_reserve_slot(&self.inflight_count, self.max_inflight_validations) {
                    warn!(
                        inflight = self.inflight_count.load(Ordering::Relaxed),
                        limit = self.max_inflight_validations,
                        "API key single-flight inflight capacity reached"
                    );
                    return Err(AuthError::Core(
                        mazbri_core::CoreError::service_unavailable("auth-argon2-inflight"),
                    ));
                }
                let (tx, _rx) = watch::channel(None);
                vacant.insert(tx.clone());
                Ok(InflightSlot::Leader(InflightLeaderGuard {
                    inflight: Arc::clone(&self.inflight),
                    inflight_count: Arc::clone(&self.inflight_count),
                    key: cache_key.to_string(),
                    tx,
                }))
            }
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn validate(&self, api_key: &str) -> AuthResult<ApiKeyAuth> {
        self.validate_with_loader(api_key, |prefix, hash, cache_key, started_at| async move {
            self.validate_from_db(&prefix, &hash, cache_key, started_at)
                .await
        })
        .await
    }

    fn try_verify_cached_hmac(
        &self,
        prefix: &str,
        secret: &str,
        started_at: Instant,
    ) -> Option<AuthResult<ApiKeyAuth>> {
        if self.config.validation_cache_ttl_secs == 0 {
            return None;
        }
        let bucket = self.credential_cache.get(prefix)?;
        let required_epoch = self.min_valid_cred_epoch.load(Ordering::Acquire);
        if bucket.epoch < required_epoch || Instant::now() >= bucket.fresh_until {
            return None;
        }
        let Ok(keyring) = mazbri_core::supplier_secrets_key() else {
            return None;
        };
        for cred in bucket.entries.iter() {
            if matches!(
                keyring.verify_parsed_api_key_mac(
                    secret.as_bytes(),
                    &cred.key_version,
                    &cred.expected_mac,
                ),
                Ok(true)
            ) {
                if let Some(exp) = cred.expires_at
                    && exp <= chrono::Utc::now()
                {
                    return Some(Err(AuthError::ApiKeyExpired(prefix.to_string())));
                }
                self.last_used_writer.record(cred.credential_id);
                debug!(
                    prefix = %prefix,
                    tenant_id = %cred.tenant_id,
                    total_elapsed_us = started_at.elapsed().as_micros(),
                    "API key credential_cache HMAC fast-path hit"
                );
                return Some(Ok(ApiKeyAuth {
                    credential_id: cred.credential_id,
                    tenant_id: cred.tenant_id,
                    api_key_prefix: prefix.to_string(),
                    scopes: cred.scopes.to_vec(),
                }));
            }
        }
        None
    }

    async fn validate_with_loader<F, Fut>(&self, api_key: &str, loader: F) -> AuthResult<ApiKeyAuth>
    where
        F: Fn(String, String, String, Instant) -> Fut,
        Fut: Future<Output = AuthResult<ApiKeyAuth>>,
    {
        let started_at = std::time::Instant::now();
        let mut parts = api_key.split('_');
        let (Some("mazbri"), Some(prefix), Some(hash), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(AuthError::InvalidApiKeyFormat(
                "Invalid API key format".to_string(),
            ));
        };

        // Step 1: HMAC in-memory fast path (zero DB, zero validation_cache write).
        if let Some(res) = self.try_verify_cached_hmac(prefix, hash, started_at) {
            return res;
        }

        let cache_key = validation_cache_key(api_key, prefix);

        loop {
            // Step 2: legacy Argon2 validation_cache lookup.
            if let Some(auth) = self.cached_validation(&cache_key, prefix, started_at) {
                return Ok(auth);
            }
            match self.acquire_inflight_slot(&cache_key)? {
                InflightSlot::Leader(guard) => {
                    if let Some(res) = self.try_verify_cached_hmac(prefix, hash, started_at) {
                        let shared: SharedValidateResult = match &res {
                            Ok(auth) => Ok(auth.clone()),
                            Err(err) => Err(SharedValidateError::from(err)),
                        };
                        guard.tx.send_replace(Some(shared));
                        return res;
                    }
                    if let Some(auth) = self.cached_validation(&cache_key, prefix, started_at) {
                        guard.tx.send_replace(Some(Ok(auth.clone())));
                        return Ok(auth);
                    }
                    let res = loader(
                        prefix.to_string(),
                        hash.to_string(),
                        cache_key.clone(),
                        started_at,
                    )
                    .await;
                    let shared: SharedValidateResult = match &res {
                        Ok(auth) => Ok(auth.clone()),
                        Err(err) => Err(SharedValidateError::from(err)),
                    };
                    guard.tx.send_replace(Some(shared));
                    return res;
                }
                InflightSlot::Follower(mut rx) => loop {
                    if let Some(shared) = rx.borrow_and_update().clone() {
                        return shared.map_err(AuthError::from);
                    }
                    if rx.changed().await.is_err() {
                        if let Some(shared) = rx.borrow_and_update().clone() {
                            return shared.map_err(AuthError::from);
                        }
                        break;
                    }
                },
            }
        }
    }

    async fn validate_from_db(
        &self,
        prefix: &str,
        hash: &str,
        cache_key: String,
        started_at: Instant,
    ) -> AuthResult<ApiKeyAuth> {
        let captured_epoch = self.cred_epoch_seq.load(Ordering::Acquire);
        let rows = sqlx::query(
            r"
            SELECT
                ac.id,
                ac.tenant_id,
                ac.credential_secret_hash,
                ac.is_active,
                ac.expires_at,
                ak.is_active AS api_key_active,
                ak.is_revoked,
                ak.expires_at AS api_key_expires_at,
                ak.scopes AS scopes
            FROM auth_credentials ac
            INNER JOIN api_keys ak ON ak.credential_id = ac.id
            WHERE ac.credential_type = 'api_key'
                AND ac.credential_id = $1
            ORDER BY ac.is_active DESC, ac.created_at DESC
            LIMIT 8
            ",
        )
        .bind(prefix)
        .fetch_all(&*self.db)
        .await?;

        if rows.is_empty() {
            return Err(Self::reject_unknown_prefix(prefix, hash));
        }

        let mut db_rows = Vec::with_capacity(rows.len());
        for row in rows {
            db_rows.push(DbApiKeyRow {
                credential_id: row.try_get("id")?,
                tenant_id: row.try_get("tenant_id")?,
                credential_secret_hash: row.try_get("credential_secret_hash")?,
                is_active: row.try_get("is_active")?,
                expires_at: row.try_get("expires_at")?,
                api_key_active: row.try_get("api_key_active")?,
                is_revoked: row.try_get("is_revoked")?,
                api_key_expires_at: row.try_get("api_key_expires_at")?,
                scopes: row.try_get("scopes")?,
            });
        }

        self.authenticate_db_rows(
            &db_rows,
            prefix,
            hash,
            cache_key,
            captured_epoch,
            started_at,
        )
        .await
    }

    fn cached_validation(
        &self,
        cache_key: &str,
        prefix: &str,
        started_at: std::time::Instant,
    ) -> Option<ApiKeyAuth> {
        if let Some(entry) = self.validation_cache.get(cache_key) {
            if entry.expires_at > Instant::now() {
                let auth = entry.auth;
                self.last_used_writer.record(auth.credential_id);
                debug!(
                    prefix = % prefix, tenant_id = % auth.tenant_id, total_elapsed_ms =
                    started_at.elapsed().as_millis(), "API key validation cache hit"
                );
                return Some(auth);
            }
            self.validation_cache.invalidate(cache_key);
        }

        None
    }

    async fn verify_stored_api_key_secret(
        &self,
        secret: &str,
        credential_secret_hash: &str,
    ) -> AuthResult<bool> {
        if mazbri_core::is_hmac_api_key_hash(credential_secret_hash) {
            let keyring = mazbri_core::supplier_secrets_key().map_err(|e| {
                AuthError::Core(mazbri_core::CoreError::Internal(format!(
                    "Root material keyring unavailable for API key verification: {e}"
                )))
            })?;
            return match keyring.verify_api_key_secret(secret.as_bytes(), credential_secret_hash) {
                Ok(matched) => Ok(matched),
                Err(err) => {
                    warn!(error = %err, "HMAC API key verification failed");
                    Ok(false)
                }
            };
        }
        if credential_secret_hash.starts_with("$argon2") {
            let verified = self
                .verify_argon2_bounded(
                    secret.as_bytes().to_vec(),
                    credential_secret_hash.to_string(),
                )
                .await?;
            return Ok(verified.is_ok());
        }
        mazbri_core::dummy_hmac_api_key_verify(secret.as_bytes());
        Ok(false)
    }

    fn spawn_lazy_upgrade_to_hmac(
        &self,
        credential_id: Uuid,
        old_argon2_hash: String,
        secret: &str,
    ) {
        let Ok(keyring) = mazbri_core::supplier_secrets_key() else {
            return;
        };
        let Ok(new_hmac_hash) = keyring.hash_api_key_secret(secret.as_bytes()) else {
            // Grace period or issuance disallowed: skip lazy upgrade cleanly.
            return;
        };
        let db = Arc::clone(&self.db);
        tokio::spawn(async move {
            match sqlx::query(
                "UPDATE auth_credentials SET credential_secret_hash = $1 WHERE id = $2 AND credential_secret_hash = $3",
            )
            .bind(&new_hmac_hash)
            .bind(credential_id)
            .bind(&old_argon2_hash)
            .execute(db.as_ref())
            .await
            {
                Ok(res) if res.rows_affected() > 0 => {
                    info!(
                        %credential_id,
                        "Upgraded legacy Argon2 API key credential hash to HMAC-SHA256"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(
                        %credential_id,
                        error = %err,
                        "Failed to upgrade legacy Argon2 API key hash to HMAC-SHA256"
                    );
                }
            }
        });
    }

    async fn authenticate_db_rows(
        &self,
        rows: &[DbApiKeyRow],
        prefix: &str,
        hash: &str,
        cache_key: String,
        captured_epoch: u64,
        started_at: std::time::Instant,
    ) -> AuthResult<ApiKeyAuth> {
        debug!(
            prefix = %prefix,
            row_count = rows.len(),
            elapsed_ms = started_at.elapsed().as_millis(),
            "API key metadata loaded from database"
        );
        // 先逐行做常量时间密钥校验，找到密码学匹配行后再检查活性/吊销/过期状态，
        // 避免通过耗时或状态码枚举禁用/过期前缀。
        for row in rows {
            let is_legacy_argon2 = row.credential_secret_hash.starts_with("$argon2");
            let verify_started_at = std::time::Instant::now();
            let matched = self
                .verify_stored_api_key_secret(hash, &row.credential_secret_hash)
                .await?;
            debug!(
                prefix = %prefix,
                legacy_argon2 = is_legacy_argon2,
                verify_elapsed_ms = verify_started_at.elapsed().as_millis(),
                total_elapsed_ms = started_at.elapsed().as_millis(),
                "API key secret verification completed"
            );
            if !matched {
                continue;
            }

            if !row.is_active || !row.api_key_active || row.is_revoked {
                return Err(AuthError::ApiKeyDisabled(prefix.to_string()));
            }
            if let Some(exp) = effective_expires_at(row.expires_at, row.api_key_expires_at)
                && exp <= chrono::Utc::now()
            {
                return Err(AuthError::ApiKeyExpired(prefix.to_string()));
            }

            self.last_used_writer.record(row.credential_id);
            let auth = ApiKeyAuth {
                credential_id: row.credential_id,
                tenant_id: row.tenant_id,
                api_key_prefix: prefix.to_string(),
                scopes: row.scopes.clone(),
            };
            if is_legacy_argon2 {
                self.spawn_lazy_upgrade_to_hmac(
                    row.credential_id,
                    row.credential_secret_hash.clone(),
                    hash,
                );
                self.insert_cached_validation(cache_key, &auth);
            } else {
                self.maybe_cache_hmac_bucket(prefix, rows, captured_epoch);
            }
            debug!(
                prefix = %prefix,
                tenant_id = %auth.tenant_id,
                total_elapsed_ms = started_at.elapsed().as_millis(),
                "API key validated successfully"
            );
            return Ok(auth);
        }

        Err(AuthError::InvalidApiKeyFormat(
            "Invalid API key".to_string(),
        ))
    }

    fn maybe_cache_hmac_bucket(&self, prefix: &str, rows: &[DbApiKeyRow], captured_epoch: u64) {
        if self.config.validation_cache_ttl_secs == 0 || rows.is_empty() {
            return;
        }
        if captured_epoch < self.min_valid_cred_epoch.load(Ordering::Acquire) {
            return;
        }
        let now = chrono::Utc::now();
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            if !row.is_active || !row.api_key_active || row.is_revoked {
                return;
            }
            let expires_at = effective_expires_at(row.expires_at, row.api_key_expires_at);
            if expires_at.is_some_and(|exp| exp <= now) {
                return;
            }
            let Ok((key_version, expected_mac)) =
                mazbri_core::parse_hmac_api_key_hash(&row.credential_secret_hash)
            else {
                return;
            };
            entries.push(CachedHmacCredential {
                credential_id: row.credential_id,
                tenant_id: row.tenant_id,
                key_version: Box::from(key_version),
                expected_mac,
                expires_at,
                scopes: Arc::from(row.scopes.as_slice()),
            });
        }
        if captured_epoch < self.min_valid_cred_epoch.load(Ordering::Acquire) {
            return;
        }
        if self
            .credential_cache
            .get(prefix)
            .is_none_or(|b| b.epoch <= captured_epoch)
        {
            let fresh_until = Instant::now() + self.jittered_credential_ttl(prefix);
            self.credential_cache.insert(
                prefix.to_string(),
                CachedCredentialBucket {
                    entries: Arc::from(entries),
                    fresh_until,
                    epoch: captured_epoch,
                },
            );
        }
    }

    fn insert_cached_validation(&self, cache_key: String, auth: &ApiKeyAuth) {
        if self.config.validation_cache_ttl_secs > 0 {
            self.validation_cache.insert(
                cache_key,
                CachedApiKeyAuth {
                    auth: auth.clone(),
                    expires_at: Instant::now()
                        + Duration::from_secs(self.config.validation_cache_ttl_secs),
                },
            );
        }
    }

    fn reject_unknown_prefix(prefix: &str, hash: &str) -> AuthError {
        // 未知前缀走等价哑 HMAC，避免随机未知前缀触发 Argon2 DoS 放大。
        mazbri_core::dummy_hmac_api_key_verify(hash.as_bytes());
        AuthError::ApiKeyNotFound(prefix.to_string())
    }

    pub fn cache_validation(&self, api_key: &str, auth: ApiKeyAuth, ttl: Duration) {
        let prefix = auth.api_key_prefix.clone();
        let cache_key = validation_cache_key(api_key, &prefix);
        self.validation_cache.insert(
            cache_key,
            CachedApiKeyAuth {
                auth,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    pub fn invalidate_all_validation_cache(&self) {
        self.validation_cache.invalidate_all();
    }

    /// 推进代际围栏并清空全部预解析 HMAC 凭证缓存（用于刷新失败时的 fail-closed 降级）。
    pub fn invalidate_all_credential_cache(&self) {
        let seq = self.cred_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.min_valid_cred_epoch.fetch_max(seq, Ordering::AcqRel);
        self.credential_cache.invalidate_all();
    }

    pub async fn shutdown(&self) {
        self.last_used_writer.shutdown().await;
    }
}

fn group_warm_hmac_rows(
    rows: Vec<WarmCredentialRow>,
) -> HashMap<String, Option<Vec<CachedHmacCredential>>> {
    let mut grouped: HashMap<String, Option<Vec<CachedHmacCredential>>> =
        HashMap::with_capacity(rows.len());
    for row in rows {
        if let Ok((key_version, expected_mac)) =
            mazbri_core::parse_hmac_api_key_hash(&row.credential_secret_hash)
        {
            let cred = CachedHmacCredential {
                credential_id: row.credential_id,
                tenant_id: row.tenant_id,
                key_version: Box::from(key_version),
                expected_mac,
                expires_at: effective_expires_at(row.expires_at, row.api_key_expires_at),
                scopes: Arc::from(row.scopes),
            };
            match grouped.get_mut(&row.prefix) {
                Some(Some(vec)) => vec.push(cred),
                Some(None) => {}
                None => {
                    grouped.insert(row.prefix, Some(vec![cred]));
                }
            }
        } else {
            // Prefix contains a non-HMAC (e.g. legacy Argon2) or malformed active row;
            // exclude from credential_cache so it falls back to read-through / validation_cache.
            grouped.insert(row.prefix, None);
        }
    }
    grouped
}

#[derive(Debug, Clone)]
pub struct ApiKeyAuth {
    pub credential_id: Uuid,
    pub tenant_id: Uuid,
    pub api_key_prefix: String,
    /// Scopes stored on `api_keys.scopes` (non-empty; `api:read` | `api:write` | `api:admin`).
    pub scopes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use argon2::password_hash::PasswordHasher;
    use tokio::sync::{Barrier, Notify};

    fn test_validator_with_permits(permits: usize) -> ApiKeyValidator {
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        let mut validator =
            ApiKeyValidator::new(Arc::new(db), Arc::new(AuthServiceConfig::default()));
        validator.argon2_semaphore = Arc::new(Semaphore::new(permits));
        validator.argon2_acquire_timeout = Duration::from_millis(80);
        validator
    }

    fn hash_secret_for_test(secret: &str) -> String {
        argon2::Argon2::default()
            .hash_password(secret.as_bytes())
            .expect("hash password")
            .to_string()
    }

    #[tokio::test]
    async fn argon2_semaphore_backpressure_returns_service_unavailable() {
        let validator = test_validator_with_permits(1);
        let _held_permit = validator
            .argon2_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("acquire single permit");

        let err = validator
            .verify_argon2_bounded(b"secret".to_vec(), crate::DUMMY_API_KEY_HASH.to_string())
            .await
            .expect_err("exhausted semaphore must fail with backpressure");
        assert!(
            matches!(
                err,
                AuthError::Core(mazbri_core::CoreError::ServiceUnavailable { .. })
            ),
            "expected ServiceUnavailable backpressure error, got {err:?}"
        );
        assert_eq!(validator.argon2_waiters.load(Ordering::Acquire), 0);
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn argon2_waiter_limit_fast_fails_with_service_unavailable() {
        let mut validator = test_validator_with_permits(1);
        validator.max_argon2_waiters = 1;
        validator.argon2_acquire_timeout = Duration::from_secs(5);
        let held_permit = validator
            .argon2_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("hold permit");

        let v1 = validator.clone();
        let queued = tokio::spawn(async move {
            v1.verify_argon2_bounded(b"s1".to_vec(), crate::DUMMY_API_KEY_HASH.to_string())
                .await
        });
        while validator.argon2_waiters.load(Ordering::Acquire) < 1 {
            tokio::task::yield_now().await;
        }

        let err = validator
            .verify_argon2_bounded(b"s2".to_vec(), crate::DUMMY_API_KEY_HASH.to_string())
            .await
            .expect_err("waiter cap overflow must immediately return 503");
        assert!(matches!(
            err,
            AuthError::Core(mazbri_core::CoreError::ServiceUnavailable { ref service })
                if service == "auth-argon2-verifier"
        ));

        drop(held_permit);
        let _ = queued.await;
        assert_eq!(validator.argon2_waiters.load(Ordering::Acquire), 0);
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn validation_cache_hit_and_invalidation_work_without_db() {
        let validator = test_validator_with_permits(2);
        let api_key = "mazbri_pref01_secretvalue";
        let tenant_id = Uuid::new_v4();
        let auth = ApiKeyAuth {
            credential_id: Uuid::new_v4(),
            tenant_id,
            api_key_prefix: "pref01".to_string(),
            scopes: vec!["api:read".to_string()],
        };
        validator.cache_validation(api_key, auth, Duration::from_secs(60));
        let hit = validator.validate(api_key).await.expect("cache hit");
        assert_eq!(hit.tenant_id, tenant_id);

        validator.invalidate_all_validation_cache();
        // After invalidation, cache lookup misses cleanly.
        assert!(
            validator
                .cached_validation(
                    &validation_cache_key(api_key, "pref01"),
                    "pref01",
                    Instant::now()
                )
                .is_none()
        );
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_valid_key_validations() {
        let mut validator = test_validator_with_permits(2);
        validator.argon2_acquire_timeout = Duration::from_secs(5);
        let api_key = "mazbri_sfvalid1_supersecret";
        let phc = hash_secret_for_test("supersecret");
        let tenant_id = Uuid::new_v4();
        let cred_id = Uuid::new_v4();
        let argon2_calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(10));

        let mut handles = Vec::with_capacity(10);
        for _ in 0..10 {
            let v = validator.clone();
            let v_inner = validator.clone();
            let phc = phc.clone();
            let calls = Arc::clone(&argon2_calls);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                v.validate_with_loader(api_key, move |prefix, hash, cache_key, _| {
                    let v = v_inner.clone();
                    let phc = phc.clone();
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        // Hold briefly so all concurrent tasks attach as followers.
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        let verified = v.verify_argon2_bounded(hash.into_bytes(), phc).await?;
                        if verified.is_err() {
                            return Err(AuthError::InvalidApiKeyFormat("Invalid API key".into()));
                        }
                        let auth = ApiKeyAuth {
                            credential_id: cred_id,
                            tenant_id,
                            api_key_prefix: prefix,
                            scopes: vec!["api:read".into()],
                        };
                        v.insert_cached_validation(cache_key, &auth);
                        Ok(auth)
                    }
                })
                .await
            }));
        }

        for h in handles {
            let auth = h.await.expect("join").expect("all 10 succeed");
            assert_eq!(auth.tenant_id, tenant_id);
        }
        assert_eq!(argon2_calls.load(Ordering::SeqCst), 1);
        assert!(validator.inflight.is_empty());
        assert_eq!(validator.inflight_count.load(Ordering::Acquire), 0);
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_invalid_key_without_negative_cache() {
        let mut validator = test_validator_with_permits(2);
        validator.argon2_acquire_timeout = Duration::from_secs(5);
        let api_key = "mazbri_sfinval1_wrongsecret";
        let argon2_calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(10));

        let mut handles = Vec::with_capacity(10);
        for _ in 0..10 {
            let v = validator.clone();
            let calls = Arc::clone(&argon2_calls);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                v.validate_with_loader(api_key, move |prefix, hash, _, _| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Err(ApiKeyValidator::reject_unknown_prefix(&prefix, &hash))
                    }
                })
                .await
            }));
        }

        for h in handles {
            let err = h.await.expect("join").expect_err("all 10 fail");
            assert!(matches!(err, AuthError::ApiKeyNotFound(ref p) if p == "sfinval1"));
        }
        assert_eq!(argon2_calls.load(Ordering::SeqCst), 1);
        assert!(validator.inflight.is_empty());
        assert_eq!(validator.inflight_count.load(Ordering::Acquire), 0);
        // Must NOT be negatively cached.
        assert!(
            validator
                .cached_validation(
                    &validation_cache_key(api_key, "sfinval1"),
                    "sfinval1",
                    Instant::now()
                )
                .is_none()
        );
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn single_flight_follower_reelects_when_leader_is_cancelled() {
        let validator = test_validator_with_permits(2);
        let api_key = "mazbri_sfcancl1_secret";
        let tenant_id = Uuid::new_v4();
        let cred_id = Uuid::new_v4();
        let leader_started = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let v1 = validator.clone();
        let started1 = Arc::clone(&leader_started);
        let calls1 = Arc::clone(&calls);
        let leader = tokio::spawn(async move {
            v1.validate_with_loader(api_key, move |_, _, _, _| {
                let started = Arc::clone(&started1);
                let calls = Arc::clone(&calls1);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    unreachable!("leader should be aborted")
                }
            })
            .await
        });

        leader_started.notified().await;

        let v2 = validator.clone();
        let v2_inner = validator.clone();
        let calls2 = Arc::clone(&calls);
        let follower = tokio::spawn(async move {
            v2.validate_with_loader(api_key, move |prefix, _, cache_key, _| {
                let v = v2_inner.clone();
                let calls = Arc::clone(&calls2);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let auth = ApiKeyAuth {
                        credential_id: cred_id,
                        tenant_id,
                        api_key_prefix: prefix,
                        scopes: vec!["api:read".into()],
                    };
                    v.insert_cached_validation(cache_key, &auth);
                    Ok(auth)
                }
            })
            .await
        });

        // Give follower a moment to subscribe to leader's watch channel.
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        let _ = leader.await;

        let auth = follower
            .await
            .expect("join follower")
            .expect("follower must re-elect and succeed");
        assert_eq!(auth.tenant_id, tenant_id);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(validator.inflight.is_empty());
        assert_eq!(validator.inflight_count.load(Ordering::Acquire), 0);
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn single_flight_capacity_limit_returns_service_unavailable() {
        let mut validator = test_validator_with_permits(2);
        validator.max_inflight_validations = 1;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let v1 = validator.clone();
        let s1 = Arc::clone(&started);
        let r1 = Arc::clone(&release);
        let occupant = tokio::spawn(async move {
            v1.validate_with_loader("mazbri_cap00001_sec", move |prefix, _, _, _| {
                let s = Arc::clone(&s1);
                let r = Arc::clone(&r1);
                async move {
                    s.notify_one();
                    r.notified().await;
                    Ok(ApiKeyAuth {
                        credential_id: Uuid::new_v4(),
                        tenant_id: Uuid::new_v4(),
                        api_key_prefix: prefix,
                        scopes: vec!["api:read".into()],
                    })
                }
            })
            .await
        });
        started.notified().await;

        let err = validator
            .validate_with_loader("mazbri_cap00002_sec", |_, _, _, _| async {
                unreachable!("must fail before running loader")
            })
            .await
            .expect_err("inflight cap overflow must return 503");
        assert!(matches!(
            err,
            AuthError::Core(mazbri_core::CoreError::ServiceUnavailable { ref service })
                if service == "auth-argon2-inflight"
        ));

        release.notify_one();
        let _ = occupant.await;
        assert_eq!(validator.inflight_count.load(Ordering::Acquire), 0);
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn verify_stored_secret_dispatches_hmac_and_legacy_argon2() {
        let keyring = mazbri_core::RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x42u8; 32])],
        )
        .expect("keyring");
        let hmac_hash = keyring
            .hash_api_key_secret(b"supersecret")
            .expect("hmac hash");
        mazbri_core::install_root_material_keyring(keyring);

        let validator = test_validator_with_permits(1);
        // Even if the Argon2 semaphore is completely exhausted, HMAC path succeeds immediately.
        let held_permit = validator
            .argon2_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("hold permit");
        assert!(
            validator
                .verify_stored_api_key_secret("supersecret", &hmac_hash)
                .await
                .expect("hmac verify ok")
        );
        assert!(
            !validator
                .verify_stored_api_key_secret("wrongsecret", &hmac_hash)
                .await
                .expect("hmac reject wrong")
        );
        // Malformed prefix returns Ok(false) without falling back to Argon2.
        assert!(
            !validator
                .verify_stored_api_key_secret("supersecret", "plain-invalid-format")
                .await
                .expect("malformed rejected")
        );
        drop(held_permit);

        // Legacy Argon2id still verifies cleanly.
        let legacy_phc = hash_secret_for_test("supersecret");
        assert!(
            validator
                .verify_stored_api_key_secret("supersecret", &legacy_phc)
                .await
                .expect("legacy argon2 verify")
        );
        validator.shutdown().await;
    }

    #[test]
    fn credential_ttl_jitter_stays_within_bounds_and_varies() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("rt");
        let validator = rt.block_on(async { test_validator_with_permits(1) });
        let mut distinct = HashSet::new();
        for i in 0..64 {
            let prefix = format!("pref{i:04}");
            let ttl = validator.jittered_credential_ttl(&prefix);
            assert!(ttl >= Duration::from_secs(255), "ttl too low: {ttl:?}");
            assert!(ttl <= Duration::from_secs(345), "ttl too high: {ttl:?}");
            distinct.insert(ttl);
        }
        assert!(distinct.len() > 1, "expected jittered TTLs to vary");
        rt.block_on(validator.shutdown());
    }

    #[test]
    fn effective_expires_at_picks_earlier_bound() {
        let t1 = chrono::Utc::now() + chrono::Duration::seconds(60);
        let t2 = t1 + chrono::Duration::seconds(120);
        assert_eq!(effective_expires_at(Some(t1), Some(t2)), Some(t1));
        assert_eq!(effective_expires_at(Some(t2), Some(t1)), Some(t1));
        assert_eq!(effective_expires_at(Some(t1), None), Some(t1));
        assert_eq!(effective_expires_at(None, Some(t2)), Some(t2));
        assert_eq!(effective_expires_at(None, None), None);
    }

    fn install_test_hmac_keyring() -> mazbri_core::RootMaterialKeyring {
        let keyring = mazbri_core::RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x42u8; 32])],
        )
        .expect("keyring");
        mazbri_core::install_root_material_keyring(keyring.clone());
        keyring
    }

    #[tokio::test]
    async fn credential_cache_warm_fast_path_and_stale_read_through_fence() {
        let keyring = install_test_hmac_keyring();
        let hmac_a = keyring.hash_api_key_secret(b"secretA").expect("hmac A");
        let hmac_b = keyring.hash_api_key_secret(b"secretB").expect("hmac B");

        let validator = test_validator_with_permits(2);
        let cred_a = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let cred_b = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();

        // Warm A & B; verify A hits fast path with zero DB calls and does NOT populate validation_cache.
        let loaded = validator
            .warm_credentials_with_fetcher(|_| async {
                Ok(vec![
                    WarmCredentialRow {
                        credential_id: cred_a,
                        tenant_id: tenant_a,
                        prefix: "prefA001".into(),
                        credential_secret_hash: hmac_a.clone(),
                        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                        api_key_expires_at: None,
                        scopes: vec!["api:read".into()],
                    },
                    WarmCredentialRow {
                        credential_id: cred_b,
                        tenant_id: tenant_b,
                        prefix: "prefB001".into(),
                        credential_secret_hash: hmac_b.clone(),
                        expires_at: None,
                        api_key_expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                        scopes: vec!["api:write".into()],
                    },
                ])
            })
            .await
            .expect("warm ok");
        assert_eq!(loaded, 2);

        let auth = validator
            .validate_with_loader("mazbri_prefA001_secretA", |_, _, _, _| async {
                panic!("HMAC fast path must not hit DB loader");
            })
            .await
            .expect("fast path hit");
        assert_eq!(auth.tenant_id, tenant_a);
        assert_eq!(auth.credential_id, cred_a);
        assert!(
            validator
                .cached_validation(
                    &validation_cache_key("mazbri_prefA001_secretA", "prefA001"),
                    "prefA001",
                    Instant::now()
                )
                .is_none(),
            "HMAC hit must not double-cache in validation_cache"
        );

        // Capture stale epoch BEFORE re-warm that evicts B; stale read-through must be fenced out.
        let stale_epoch = validator.cred_epoch_seq.load(Ordering::Acquire);
        let loaded2 = validator
            .warm_credentials_with_fetcher(|_| async {
                Ok(vec![WarmCredentialRow {
                    credential_id: cred_a,
                    tenant_id: tenant_a,
                    prefix: "prefA001".into(),
                    credential_secret_hash: hmac_a.clone(),
                    expires_at: None,
                    api_key_expires_at: None,
                    scopes: vec!["api:read".into()],
                }])
            })
            .await
            .expect("second warm ok");
        assert_eq!(loaded2, 1);
        assert!(validator.credential_cache.get("prefB001").is_none());

        validator.maybe_cache_hmac_bucket(
            "prefB001",
            &[DbApiKeyRow {
                credential_id: cred_b,
                tenant_id: tenant_b,
                credential_secret_hash: hmac_b,
                is_active: true,
                expires_at: None,
                api_key_active: true,
                is_revoked: false,
                api_key_expires_at: None,
                scopes: vec!["api:write".into()],
            }],
            stale_epoch,
        );
        assert!(
            validator.credential_cache.get("prefB001").is_none(),
            "stale read-through must be blocked by warm_commit_epoch fence"
        );
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn credential_cache_concurrent_invalidation_aborts_warm_writeback() {
        let keyring = install_test_hmac_keyring();
        let hmac_c = keyring.hash_api_key_secret(b"secretC").expect("hmac C");
        let validator = test_validator_with_permits(2);

        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let v_warm = validator.clone();
        let s1 = Arc::clone(&started);
        let g1 = Arc::clone(&gate);
        let warm_task = tokio::spawn(async move {
            v_warm
                .warm_credentials_with_fetcher(move |_| async move {
                    s1.notify_one();
                    g1.notified().await;
                    Ok(vec![WarmCredentialRow {
                        credential_id: Uuid::new_v4(),
                        tenant_id: Uuid::new_v4(),
                        prefix: "prefC001".into(),
                        credential_secret_hash: hmac_c,
                        expires_at: None,
                        api_key_expires_at: None,
                        scopes: vec!["api:read".into()],
                    }])
                })
                .await
        });
        started.notified().await;
        validator.invalidate_all_credential_cache();
        gate.notify_one();
        let aborted = warm_task.await.expect("join").expect("ok(0)");
        assert_eq!(aborted, 0);
        assert!(validator.credential_cache.get("prefC001").is_none());
        validator.shutdown().await;
    }

    #[tokio::test]
    async fn authenticate_db_rows_enforces_revocation_expiration_and_collision() {
        let keyring = install_test_hmac_keyring();
        let hmac_a = keyring.hash_api_key_secret(b"secretA").expect("hmac A");
        let hmac_b = keyring.hash_api_key_secret(b"secretB").expect("hmac B");
        let validator = test_validator_with_permits(2);
        let cred_a = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let cred_b = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();

        let fresh_epoch = validator.cred_epoch_seq.load(Ordering::Acquire);
        let revoked_err = validator
            .authenticate_db_rows(
                &[DbApiKeyRow {
                    credential_id: cred_b,
                    tenant_id: tenant_b,
                    credential_secret_hash: hmac_b.clone(),
                    is_active: true,
                    expires_at: None,
                    api_key_active: true,
                    is_revoked: true,
                    api_key_expires_at: None,
                    scopes: vec!["api:read".into()],
                }],
                "prefB001",
                "secretB",
                "ck".into(),
                fresh_epoch,
                Instant::now(),
            )
            .await
            .expect_err("revoked key must fail");
        assert!(matches!(revoked_err, AuthError::ApiKeyDisabled(_)));
        assert!(validator.credential_cache.get("prefB001").is_none());

        let expired_ak_err = validator
            .authenticate_db_rows(
                &[DbApiKeyRow {
                    credential_id: cred_b,
                    tenant_id: tenant_b,
                    credential_secret_hash: hmac_b.clone(),
                    is_active: true,
                    expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                    api_key_active: true,
                    is_revoked: false,
                    api_key_expires_at: Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
                    scopes: vec!["api:read".into()],
                }],
                "prefB001",
                "secretB",
                "ck".into(),
                fresh_epoch,
                Instant::now(),
            )
            .await
            .expect_err("expired api_keys.expires_at must fail");
        assert!(matches!(expired_ak_err, AuthError::ApiKeyExpired(_)));
        assert!(validator.credential_cache.get("prefB001").is_none());

        let matched_second = validator
            .authenticate_db_rows(
                &[
                    DbApiKeyRow {
                        credential_id: cred_a,
                        tenant_id: tenant_a,
                        credential_secret_hash: hmac_a,
                        is_active: true,
                        expires_at: None,
                        api_key_active: true,
                        is_revoked: false,
                        api_key_expires_at: None,
                        scopes: vec!["api:read".into()],
                    },
                    DbApiKeyRow {
                        credential_id: cred_b,
                        tenant_id: tenant_b,
                        credential_secret_hash: hmac_b,
                        is_active: true,
                        expires_at: None,
                        api_key_active: true,
                        is_revoked: false,
                        api_key_expires_at: None,
                        scopes: vec!["api:write".into()],
                    },
                ],
                "shared01",
                "secretB",
                "ck".into(),
                fresh_epoch,
                Instant::now(),
            )
            .await
            .expect("second row matches");
        assert_eq!(matched_second.tenant_id, tenant_b);
        assert_eq!(
            validator
                .credential_cache
                .get("shared01")
                .expect("bucket cached")
                .entries
                .len(),
            2
        );
        validator.shutdown().await;
    }
}
