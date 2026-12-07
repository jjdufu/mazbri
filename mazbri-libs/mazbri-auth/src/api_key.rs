use super::{AuthResult, AuthServiceConfig, error::AuthError};
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

const MAX_BUFFER_SIZE: usize = 10_000;
/// Cap validation-cache entries so RSS cannot grow unbounded with unique keys.
const DEFAULT_MAX_VALIDATION_CACHE_ENTRIES: usize = 10_000;
/// Max wait time to acquire an Argon2 verification concurrency slot before returning 503.
const ARGON2_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(50);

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
    /// Bounded concurrency gate for CPU/memory-intensive Argon2 verification tasks.
    argon2_semaphore: Arc<Semaphore>,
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
            argon2_semaphore: Arc::new(Semaphore::new(default_argon2_concurrency())),
        }
    }

    async fn verify_argon2_bounded(
        &self,
        hash_bytes: Vec<u8>,
        phc_hash: String,
    ) -> AuthResult<Result<(), AuthError>> {
        let permit = tokio::time::timeout(
            ARGON2_ACQUIRE_TIMEOUT,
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn validate(&self, api_key: &str) -> AuthResult<ApiKeyAuth> {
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

        if let Some(auth) = self.cached_validation(&cache_key, prefix, started_at) {
            return Ok(auth);
        }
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
        debug!(
            prefix = % prefix, tenant_id = % auth.tenant_id, total_elapsed_ms =
            started_at.elapsed().as_millis(), "API key validated successfully"
        );
        Ok(auth)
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

    fn test_validator_with_permits(permits: usize) -> ApiKeyValidator {
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        let mut validator =
            ApiKeyValidator::new(Arc::new(db), Arc::new(AuthServiceConfig::default()));
        validator.argon2_semaphore = Arc::new(Semaphore::new(permits));
        validator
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
}
