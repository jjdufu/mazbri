use super::{AuthResult, AuthServiceConfig, error::AuthError};
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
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
    /// Keys are `prefix:sha256(full_key)` — never the raw secret.
    validation_cache: moka::sync::Cache<String, CachedApiKeyAuth>,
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
        Self {
            db,
            config,
            last_used_writer,
            validation_cache,
            inflight: Arc::new(DashMap::new()),
            inflight_count: Arc::new(AtomicUsize::new(0)),
            max_inflight_validations: MAX_INFLIGHT_VALIDATIONS,
            argon2_semaphore: Arc::new(Semaphore::new(default_argon2_concurrency())),
            argon2_waiters: Arc::new(AtomicUsize::new(0)),
            max_argon2_waiters: MAX_ARGON2_WAITERS,
            argon2_acquire_timeout: ARGON2_ACQUIRE_TIMEOUT,
        }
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

    async fn validate_with_loader<F, Fut>(&self, api_key: &str, loader: F) -> AuthResult<ApiKeyAuth>
    where
        F: Fn(String, String, String, Instant) -> Fut,
        Fut: Future<Output = AuthResult<ApiKeyAuth>>,
    {
        let started_at = std::time::Instant::now();
        let parts: Vec<&str> = api_key.split('_').collect();
        if parts.len() != 3 || parts[0] != "mazbri" {
            return Err(AuthError::InvalidApiKeyFormat(
                "Invalid API key format".to_string(),
            ));
        }
        let prefix = parts[1];
        let hash = parts[2];
        let cache_key = validation_cache_key(api_key, prefix);

        loop {
            if let Some(auth) = self.cached_validation(&cache_key, prefix, started_at) {
                return Ok(auth);
            }
            match self.acquire_inflight_slot(&cache_key)? {
                InflightSlot::Leader(guard) => {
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
        let row_opt = sqlx::query(
            r"
            SELECT
                ac.id,
                ac.tenant_id,
                ac.credential_secret_hash,
                ac.is_active,
                ak.is_active AS api_key_active,
                ac.expires_at,
                ak.scopes AS scopes
            FROM auth_credentials ac
            LEFT JOIN api_keys ak ON ak.credential_id = ac.id
            WHERE ac.credential_type = 'api_key'
                AND ac.credential_id = $1
            ",
        )
        .bind(prefix)
        .fetch_optional(&*self.db)
        .await?;

        if let Some(row) = row_opt {
            self.authenticate_row(&row, prefix, hash, cache_key, started_at)
                .await
        } else {
            Err(self.reject_unknown_prefix(prefix, hash).await)
        }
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

    async fn authenticate_row(
        &self,
        row: &sqlx::postgres::PgRow,
        prefix: &str,
        hash: &str,
        cache_key: String,
        started_at: std::time::Instant,
    ) -> AuthResult<ApiKeyAuth> {
        debug!(
            prefix = % prefix, elapsed_ms = started_at.elapsed().as_millis(),
            "API key metadata loaded from database"
        );
        // 先做常量时间 Argon2 密钥校验，避免通过耗时或状态码枚举禁用/过期前缀。
        let credential_secret_hash: String = row.try_get("credential_secret_hash")?;
        let verify_started_at = std::time::Instant::now();
        let verify_result = self
            .verify_argon2_bounded(hash.as_bytes().to_vec(), credential_secret_hash)
            .await?;
        debug!(
            prefix = % prefix, verify_elapsed_ms = verify_started_at.elapsed()
            .as_millis(), total_elapsed_ms = started_at.elapsed().as_millis(),
            "API key secret verification completed"
        );
        if verify_result.is_err() {
            return Err(AuthError::InvalidApiKeyFormat(
                "Invalid API key".to_string(),
            ));
        }

        let is_active: bool = row.try_get("is_active")?;
        let api_key_active: Option<bool> = row.try_get("api_key_active")?;
        if !is_active || api_key_active == Some(false) {
            return Err(AuthError::ApiKeyDisabled(prefix.to_string()));
        }
        let expires_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("expires_at")?;
        if let Some(exp) = expires_at
            && exp < chrono::Utc::now()
        {
            return Err(AuthError::ApiKeyExpired(prefix.to_string()));
        }

        let credential_id: Uuid = row.try_get("id")?;
        let tenant_id: Uuid = row.try_get("tenant_id")?;
        let scopes: Vec<String> = row.try_get("scopes")?;
        self.last_used_writer.record(credential_id);
        let auth = ApiKeyAuth {
            credential_id,
            tenant_id,
            api_key_prefix: prefix.to_string(),
            scopes,
        };
        self.insert_cached_validation(cache_key, &auth);
        debug!(
            prefix = % prefix, tenant_id = % auth.tenant_id, total_elapsed_ms =
            started_at.elapsed().as_millis(), "API key validated successfully"
        );
        Ok(auth)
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

    async fn reject_unknown_prefix(&self, prefix: &str, hash: &str) -> AuthError {
        if let Err(backpressure_err) = self
            .verify_argon2_bounded(
                hash.as_bytes().to_vec(),
                crate::DUMMY_API_KEY_HASH.to_string(),
            )
            .await
        {
            return backpressure_err;
        }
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

    pub async fn shutdown(&self) {
        self.last_used_writer.shutdown().await;
    }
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
            let v_inner = validator.clone();
            let calls = Arc::clone(&argon2_calls);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                v.validate_with_loader(api_key, move |prefix, hash, _, _| {
                    let v = v_inner.clone();
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Err(v.reject_unknown_prefix(&prefix, &hash).await)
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
}
