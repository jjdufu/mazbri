use super::cache::{Cache, CacheEntry, MemoryCache};
use super::config::CacheConfig;
use super::metrics::{
    CacheOperationRecorder, add_tenant_size_estimate, clear_all_tenant_size_estimates,
    get_tenant_size_estimate, reset_tenant_size_estimate, sub_tenant_size_estimate,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use mazbri_core::CoreError;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::{RedisClient, sha256_hex};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::Instrument;
use uuid::Uuid;

pub const SHARED_MEMORY_NAMESPACE: &str = "__shared__";
pub const KEY_INVALIDATION_PREFIX: &str = "__del__:";

/// Short TTL for per-tenant `cache_configs` resolution (including negative cache).
const CONFIG_RESOLVE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Upper bound for in-process L1 memory cache capacity when `max_cache_size` is large.
const MAX_L1_MEMORY_CAPACITY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
struct CachedTenantConfig {
    config: CacheConfig,
    enabled: bool,
    fetched_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisCacheEnvelope {
    value: String,
    metadata: serde_json::Value,
    created_at: DateTime<Utc>,
    ttl_secs: u64,
}

impl RedisCacheEnvelope {
    fn new(value: Vec<u8>, ttl_secs: u64, metadata: serde_json::Value) -> Self {
        Self {
            value: STANDARD.encode(value),
            metadata,
            created_at: Utc::now(),
            ttl_secs,
        }
    }

    fn remaining_ttl_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        let expires_at =
            self.created_at + chrono::Duration::seconds(i64::saturating_from(self.ttl_secs));
        let remaining = (expires_at - now).num_seconds();
        if remaining <= 0 {
            None
        } else {
            Some(u64::saturating_from(remaining))
        }
    }

    fn into_entry_at(self, now: DateTime<Utc>) -> Result<Option<CacheEntry>, CoreError> {
        let Some(remaining_ttl) = self.remaining_ttl_secs(now) else {
            return Ok(None);
        };
        let value = STANDARD.decode(&self.value).map_err(|e| {
            CoreError::Validation(format!(
                "Cache base64 decode failed: {e}. This indicates corrupted cache data."
            ))
        })?;
        let expires_at =
            self.created_at + chrono::Duration::seconds(i64::saturating_from(self.ttl_secs));
        Ok(Some(CacheEntry {
            value,
            ttl: remaining_ttl,
            expires_at,
            metadata: self.metadata,
        }))
    }
}

fn validate_tenant_id_segment(tenant_id: &str) -> Result<(), CoreError> {
    if tenant_id
        .chars()
        .any(|c| matches!(c, '*' | '?' | '[' | ']' | '\\'))
    {
        return Err(CoreError::Validation(format!(
            "invalid tenant_id contains Redis glob metacharacters: '{tenant_id}'"
        )));
    }
    Ok(())
}

fn parse_api_ttl_json(
    tenant_id: &str,
    api_ttl: serde_json::Value,
) -> Result<HashMap<String, u64>, CoreError> {
    if api_ttl.is_null() {
        return Ok(HashMap::new());
    }
    serde_json::from_value::<HashMap<String, u64>>(api_ttl).map_err(|err| {
        tracing::error!(
            tenant_id = %tenant_id,
            error = %err,
            "Failed to parse non-null cache_configs.api_ttl; retaining previous valid config cache"
        );
        CoreError::Config(format!(
            "invalid cache_configs.api_ttl for tenant {tenant_id}: {err}"
        ))
    })
}

#[derive(Clone)]
pub struct RedisCache {
    db: Arc<PgPool>,
    config: Arc<CacheConfig>,
    memory_cache: Arc<MemoryCache>,
    redis: RedisClient,
    /// Per-tenant `cache_configs` snapshot, including negative (`enabled=false`) entries.
    config_resolve_cache: Arc<DashMap<String, CachedTenantConfig>>,
    /// How many times `resolve_config` actually queried Postgres (for tests / diagnostics).
    config_db_fetches: Arc<AtomicU64>,
    hit_count: Arc<AtomicU64>,
    miss_count: Arc<AtomicU64>,
}

impl RedisCache {
    fn redis_unavailable(error: impl std::fmt::Display) -> CoreError {
        CoreError::service_unavailable(format!("redis: {error}"))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn new(
        db: Arc<PgPool>,
        config: CacheConfig,
        redis_url: &str,
    ) -> anyhow::Result<Self> {
        let redis = RedisClient::connect(redis_url).await?;
        Ok(Self::with_client(db, config, redis))
    }

    #[must_use]
    pub fn with_client(db: Arc<PgPool>, config: CacheConfig, redis: RedisClient) -> Self {
        let l1_capacity = config.max_cache_size.clamp(1, MAX_L1_MEMORY_CAPACITY_BYTES);
        let memory_cache = Arc::new(MemoryCache::new(l1_capacity, config.max_entry_size));
        Self {
            db,
            config: Arc::new(config),
            memory_cache,
            redis,
            config_resolve_cache: Arc::new(DashMap::new()),
            config_db_fetches: Arc::new(AtomicU64::new(0)),
            hit_count: Arc::new(AtomicU64::new(0)),
            miss_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Drop a tenant's resolved `cache_configs` entry so the next call reloads from Postgres.
    pub fn invalidate_config_cache(&self, tenant_id: &str) {
        self.config_resolve_cache.remove(tenant_id);
    }

    /// Clears all in-process L1 entries and resolved tenant config snapshots.
    pub fn clear_all_memory(&self) {
        self.config_resolve_cache.clear();
        self.memory_cache.clear_all();
    }

    #[must_use]
    pub fn redis(&self) -> &RedisClient {
        &self.redis
    }

    #[must_use]
    pub fn memory_cache(&self) -> &Arc<MemoryCache> {
        &self.memory_cache
    }

    /// Number of Postgres fetches performed by `resolve_config` (includes negative-cache fills).
    #[must_use]
    pub fn config_db_fetch_count(&self) -> u64 {
        self.config_db_fetches.load(Ordering::Relaxed)
    }

    fn memory_namespace<'a>(config: &CacheConfig, tenant_id: &'a str) -> &'a str {
        if config.tenant_isolated {
            tenant_id
        } else {
            SHARED_MEMORY_NAMESPACE
        }
    }

    async fn resolve_config(
        &self,
        tenant_id: &str,
    ) -> Result<(CacheConfig, bool), mazbri_core::CoreError> {
        if let Some(entry) = self.config_resolve_cache.get(tenant_id)
            && entry.fetched_at.elapsed() < CONFIG_RESOLVE_CACHE_TTL
        {
            return Ok((entry.config.clone(), entry.enabled));
        }

        let resolved = self.fetch_config_from_db(tenant_id).await?;
        self.config_resolve_cache.insert(
            tenant_id.to_string(),
            CachedTenantConfig {
                config: resolved.0.clone(),
                enabled: resolved.1,
                fetched_at: Instant::now(),
            },
        );
        Ok(resolved)
    }

    async fn fetch_config_from_db(
        &self,
        tenant_id: &str,
    ) -> Result<(CacheConfig, bool), mazbri_core::CoreError> {
        self.config_db_fetches.fetch_add(1, Ordering::Relaxed);
        let Ok(tenant_uuid) = Uuid::parse_str(tenant_id) else {
            return Ok(((*self.config).clone(), true));
        };
        let row = sqlx::query(
            r"
            SELECT enabled, default_ttl, max_cache_size, api_ttl, tenant_isolated
            FROM cache_configs
            WHERE tenant_id = $1
            ",
        )
        .bind(tenant_uuid)
        .fetch_optional(&*self.db)
        .await?;
        // No tenant cache_configs row → caching disabled (config is the control plane switch).
        // Negative-cached by the caller so every request does not hit Postgres.
        let Some(row) = row else {
            return Ok(((*self.config).clone(), false));
        };
        let enabled: bool = row.try_get("enabled")?;
        let default_ttl: i32 = row.try_get("default_ttl")?;
        let max_cache_size: i32 = row.try_get("max_cache_size")?;
        let api_ttl: serde_json::Value = row.try_get("api_ttl")?;
        let tenant_isolated: bool = row.try_get("tenant_isolated")?;
        let api_ttl_map = parse_api_ttl_json(tenant_id, api_ttl)?;
        Ok((
            CacheConfig {
                default_ttl: u64::saturating_from(default_ttl),
                max_cache_size: u64::saturating_from(max_cache_size),
                max_entry_size: self.config.max_entry_size,
                api_ttl: api_ttl_map,
                tenant_isolated,
            },
            enabled,
        ))
    }

    fn redis_key_for_config(&self, config: &CacheConfig, tenant_id: &str, key: &str) -> String {
        let (ns, cache_key) = if config.tenant_isolated {
            (tenant_id, key.to_string())
        } else {
            (SHARED_MEMORY_NAMESPACE, format!("shared:{key}"))
        };
        format!(
            "{}:cache:{}:{}",
            self.redis.key_prefix(),
            ns,
            sha256_hex(&cache_key)
        )
    }

    async fn encode_and_store(
        &self,
        config: &CacheConfig,
        tenant_id: &str,
        key: &str,
        value: Vec<u8>,
        ttl: std::time::Duration,
        metadata: serde_json::Value,
    ) -> Result<(), mazbri_core::CoreError> {
        let ttl_secs = ttl.as_secs().max(1);
        let redis_key = self.redis_key_for_config(config, tenant_id, key);
        let envelope = RedisCacheEnvelope::new(value, ttl_secs, metadata);
        let payload = serde_json::to_vec(&envelope)
            .map_err(|error| mazbri_core::CoreError::Validation(error.to_string()))?;
        self.redis
            .set_ex_bytes(&redis_key, &payload, usize::saturating_from(ttl_secs))
            .await
            .map_err(Self::redis_unavailable)?;
        Ok(())
    }

    fn decode_entry(
        cached: &[u8],
        now: DateTime<Utc>,
    ) -> Result<Option<CacheEntry>, mazbri_core::CoreError> {
        let envelope: RedisCacheEnvelope = serde_json::from_slice(cached)
            .map_err(|error| mazbri_core::CoreError::Validation(error.to_string()))?;
        envelope.into_entry_at(now)
    }

    /// Explicitly clears only the global `"__shared__"` cache partition across L1 and Redis (`UNLINK`).
    ///
    /// # Errors
    ///
    /// 底层 Redis 依赖失败时返回错误。
    pub async fn clear_shared_with_count(&self) -> Result<u64, mazbri_core::CoreError> {
        self.memory_cache.clear_tenant(SHARED_MEMORY_NAMESPACE);
        let pattern = format!(
            "{}:cache:{}:*",
            self.redis.key_prefix(),
            SHARED_MEMORY_NAMESPACE
        );
        let keys = self
            .redis
            .scan_match(&pattern)
            .await
            .map_err(Self::redis_unavailable)?;
        let mut deleted = 0_u64;
        for chunk in keys.chunks(500) {
            let count = self
                .redis
                .unlink_multiple(chunk)
                .await
                .map_err(Self::redis_unavailable)?;
            deleted = deleted.saturating_add(count);
        }
        let inv_channel = self.redis.cache_l1_invalidation_channel();
        if let Err(err) = self
            .redis
            .publish(&inv_channel, SHARED_MEMORY_NAMESPACE)
            .await
        {
            tracing::debug!(
                error = %err,
                "Failed to publish shared cache L1 invalidation message"
            );
        }
        Ok(deleted)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn clear_tenant_with_count(
        &self,
        tenant_id: &str,
    ) -> Result<u64, mazbri_core::CoreError> {
        let trimmed = tenant_id.trim();
        if trimmed == SHARED_MEMORY_NAMESPACE {
            return self.clear_shared_with_count().await;
        }
        if trimmed.is_empty() {
            self.clear_all_memory();
            clear_all_tenant_size_estimates();
        } else {
            validate_tenant_id_segment(trimmed)?;
            self.invalidate_config_cache(trimmed);
            self.memory_cache.clear_tenant(trimmed);
            reset_tenant_size_estimate(trimmed);
        }
        let pattern = if trimmed.is_empty() {
            format!("{}:cache:*", self.redis.key_prefix())
        } else {
            format!("{}:cache:{}:*", self.redis.key_prefix(), trimmed)
        };
        let keys = self
            .redis
            .scan_match(&pattern)
            .await
            .map_err(Self::redis_unavailable)?;
        let mut deleted = 0_u64;
        for chunk in keys.chunks(500) {
            let count = self
                .redis
                .unlink_multiple(chunk)
                .await
                .map_err(Self::redis_unavailable)?;
            deleted = deleted.saturating_add(count);
        }
        let inv_channel = self.redis.cache_l1_invalidation_channel();
        let inv_payload = if trimmed.is_empty() { "*" } else { trimmed };
        if let Err(err) = self.redis.publish(&inv_channel, inv_payload).await {
            tracing::debug!(error = %err, "Failed to publish cache L1 invalidation message");
        }
        Ok(deleted)
    }

    /// Set a value, optionally resolving TTL from tenant `api_ttl` via `endpoint`.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_with_endpoint(
        &self,
        tenant_id: &str,
        key: &str,
        value: Vec<u8>,
        ttl: std::time::Duration,
        endpoint: Option<&str>,
    ) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("set");
        let _timer = recorder.start_timer();
        let (config, enabled) = self.resolve_config(tenant_id).await?;
        if !enabled {
            recorder.record_success();
            return Ok(());
        }
        if value.len() as u64 > config.max_entry_size {
            recorder.record_error();
            return Err(mazbri_core::CoreError::Validation(format!(
                "缓存值大小超过限制 ({} bytes, max: {} bytes)",
                value.len(),
                config.max_entry_size
            )));
        }
        let effective_ttl = if ttl.is_zero() {
            if let Some(path) = endpoint.filter(|p| !p.is_empty()) {
                config.get_ttl(path)
            } else {
                std::time::Duration::from_secs(config.default_ttl)
            }
        } else {
            ttl
        };
        self.encode_and_store(
            &config,
            tenant_id,
            key,
            value.clone(),
            effective_ttl,
            serde_json::json!({}),
        )
        .await?;
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        let value_len = value.len();
        let entry = CacheEntry::new(value, effective_ttl.as_secs(), serde_json::json!({}));
        let _ = self.memory_cache.insert(memory_tenant_id, key, entry);
        add_tenant_size_estimate(tenant_id, i64::saturating_from(value_len));
        recorder.record_success();
        Ok(())
    }

    /// O(1) cache statistics backed by lock-free `moka` & `AtomicU64` counters (no Redis `SCAN`).
    ///
    /// # Errors
    ///
    /// `tenant_id` 含非法通配符时返回参数校验错误。
    pub fn stats(&self, tenant_id: Option<&str>) -> Result<CacheStats, mazbri_core::CoreError> {
        let hit_count = self.hit_count.load(Ordering::Relaxed);
        let miss_count = self.miss_count.load(Ordering::Relaxed);
        let eviction_count = self.memory_cache.eviction_count();
        if let Some(tid) = tenant_id {
            let trimmed = tid.trim();
            if !trimmed.is_empty() {
                validate_tenant_id_segment(trimmed)?;
                return Ok(CacheStats {
                    total_entries: self.memory_cache.entry_count(),
                    total_size: get_tenant_size_estimate(trimmed),
                    expired_entries: eviction_count,
                    hit_count,
                    miss_count,
                });
            }
        }
        Ok(CacheStats {
            total_entries: self.memory_cache.entry_count(),
            total_size: self.memory_cache.weighted_size(),
            expired_entries: eviction_count,
            hit_count,
            miss_count,
        })
    }
}

impl RedisCache {
    /// 两级查找（进程内 → Redis）；`cache.get` span 包在外层。
    async fn get_entry(
        &self,
        tenant_id: &str,
        key: &str,
    ) -> Result<Option<CacheEntry>, mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("get");
        let _timer = recorder.start_timer();
        let (config, enabled) = self.resolve_config(tenant_id).await?;
        if !enabled {
            self.miss_count.fetch_add(1, Ordering::Relaxed);
            recorder.record_miss();
            return Ok(None);
        }
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        if let Some(entry) = self.memory_cache.get(memory_tenant_id, key) {
            if !entry.is_expired() {
                self.hit_count.fetch_add(1, Ordering::Relaxed);
                recorder.record_hit();
                return Ok(Some((*entry).clone()));
            }
            let _ = self.memory_cache.remove(memory_tenant_id, key);
        }
        let redis_key = self.redis_key_for_config(&config, tenant_id, key);
        let cached = self
            .redis
            .get_bytes(&redis_key)
            .await
            .map_err(Self::redis_unavailable)?;
        if let Some(bytes) = cached {
            if let Some(entry) = Self::decode_entry(&bytes, Utc::now())? {
                let _ = self
                    .memory_cache
                    .insert(memory_tenant_id, key, entry.clone());
                self.hit_count.fetch_add(1, Ordering::Relaxed);
                recorder.record_hit();
                Ok(Some(entry))
            } else {
                self.miss_count.fetch_add(1, Ordering::Relaxed);
                recorder.record_miss();
                Ok(None)
            }
        } else {
            self.miss_count.fetch_add(1, Ordering::Relaxed);
            recorder.record_miss();
            Ok(None)
        }
    }
}

#[async_trait::async_trait]
impl Cache for RedisCache {
    async fn get(
        &self,
        tenant_id: &str,
        key: &str,
    ) -> Result<Option<CacheEntry>, mazbri_core::CoreError> {
        let span = tracing::info_span!(
            "cache.get",
            otel.kind = "client",
            hit = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let result = self
            .get_entry(tenant_id, key)
            .instrument(span.clone())
            .await;
        match &result {
            Ok(entry) => {
                span.record("hit", entry.is_some());
            }
            Err(_) => {
                span.record("otel.status_code", "ERROR");
            }
        }
        result
    }

    async fn set(
        &self,
        tenant_id: &str,
        key: &str,
        value: Vec<u8>,
        ttl: std::time::Duration,
    ) -> Result<(), mazbri_core::CoreError> {
        let span = tracing::info_span!(
            "cache.set",
            otel.kind = "client",
            ttl_secs = ttl.as_secs(),
            otel.status_code = tracing::field::Empty,
        );
        let result = self
            .set_with_endpoint(tenant_id, key, value, ttl, None)
            .instrument(span.clone())
            .await;
        if result.is_err() {
            span.record("otel.status_code", "ERROR");
        }
        result
    }

    async fn delete(&self, tenant_id: &str, key: &str) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("delete");
        let _timer = recorder.start_timer();
        let (config, _) = self.resolve_config(tenant_id).await?;
        let redis_key = self.redis_key_for_config(&config, tenant_id, key);
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        let removed_bytes = if let Some(entry) = self.memory_cache.remove(memory_tenant_id, key) {
            Some(entry.value.len())
        } else {
            self.redis
                .get_bytes(&redis_key)
                .await
                .ok()
                .flatten()
                .map(|raw| {
                    serde_json::from_slice::<RedisCacheEnvelope>(&raw)
                        .ok()
                        .and_then(|env| STANDARD.decode(&env.value).ok())
                        .map_or(raw.len(), |decoded| decoded.len())
                })
        };
        let deleted = self
            .redis
            .del(&redis_key)
            .await
            .map_err(Self::redis_unavailable)?;
        if deleted > 0
            && let Some(bytes) = removed_bytes
        {
            sub_tenant_size_estimate(tenant_id, i64::saturating_from(bytes));
        }
        let inv_channel = self.redis.cache_l1_invalidation_channel();
        let inv_payload = format!("{KEY_INVALIDATION_PREFIX}{memory_tenant_id}:{key}");
        if let Err(err) = self.redis.publish(&inv_channel, &inv_payload).await {
            tracing::debug!(
                error = %err,
                "Failed to publish single-key cache L1 invalidation message"
            );
        }
        recorder.record_success();
        Ok(())
    }

    async fn clear_tenant(&self, tenant_id: &str) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("clear_tenant");
        let deleted = self.clear_tenant_with_count(tenant_id).await?;
        if deleted > 0 {
            recorder.record_success();
        } else {
            recorder.record_not_found();
        }
        Ok(())
    }

    async fn exists(&self, tenant_id: &str, key: &str) -> Result<bool, mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("exists");
        let _timer = recorder.start_timer();
        let (config, enabled) = self.resolve_config(tenant_id).await?;
        if !enabled {
            recorder.record_success();
            return Ok(false);
        }
        let redis_key = self.redis_key_for_config(&config, tenant_id, key);
        let exists = self
            .redis
            .exists(&redis_key)
            .await
            .map_err(Self::redis_unavailable)?;
        let _ = Self::memory_namespace(&config, tenant_id);
        recorder.record_success();
        Ok(exists)
    }

    async fn get_multi(
        &self,
        tenant_id: &str,
        keys: &[String],
    ) -> Result<Vec<Option<CacheEntry>>, mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("get_multi");
        let _timer = recorder.start_timer();
        let (config, enabled) = self.resolve_config(tenant_id).await?;
        if !enabled || keys.is_empty() {
            recorder.record_success();
            return Ok(vec![None; keys.len()]);
        }
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        let mut results: Vec<Option<CacheEntry>> = vec![None; keys.len()];
        let mut missed_indices = Vec::new();
        let mut missed_redis_keys = Vec::new();
        for (idx, key) in keys.iter().enumerate() {
            if let Some(entry) = self.memory_cache.get(memory_tenant_id, key) {
                if !entry.is_expired() {
                    self.hit_count.fetch_add(1, Ordering::Relaxed);
                    results[idx] = Some((*entry).clone());
                    continue;
                }
                let _ = self.memory_cache.remove(memory_tenant_id, key);
            }
            missed_indices.push(idx);
            missed_redis_keys.push(self.redis_key_for_config(&config, tenant_id, key));
        }

        if !missed_redis_keys.is_empty() {
            let values = self
                .redis
                .mget_bytes(&missed_redis_keys)
                .await
                .map_err(Self::redis_unavailable)?;
            let now = Utc::now();
            for (orig_idx, value) in missed_indices.into_iter().zip(values) {
                match value {
                    Some(bytes) => match Self::decode_entry(&bytes, now)? {
                        Some(entry) => {
                            let _ = self.memory_cache.insert(
                                memory_tenant_id,
                                &keys[orig_idx],
                                entry.clone(),
                            );
                            self.hit_count.fetch_add(1, Ordering::Relaxed);
                            results[orig_idx] = Some(entry);
                        }
                        None => {
                            self.miss_count.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    None => {
                        self.miss_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        recorder.record_success();
        Ok(results)
    }

    async fn set_multi(
        &self,
        tenant_id: &str,
        entries: Vec<(String, Vec<u8>, std::time::Duration)>,
    ) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("set_multi");
        let _timer = recorder.start_timer();
        let (config, enabled) = self.resolve_config(tenant_id).await?;
        if !enabled || entries.is_empty() {
            recorder.record_success();
            return Ok(());
        }
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        let mut pipeline_items = Vec::with_capacity(entries.len());
        let mut l1_items = Vec::with_capacity(entries.len());

        for (key, value, ttl) in entries {
            if value.len() as u64 > config.max_entry_size {
                recorder.record_error();
                return Err(mazbri_core::CoreError::Validation(format!(
                    "缓存值大小超过限制 ({} bytes, max: {} bytes)",
                    value.len(),
                    config.max_entry_size
                )));
            }
            let effective_ttl = if ttl.is_zero() {
                std::time::Duration::from_secs(config.default_ttl)
            } else {
                ttl
            };
            let ttl_secs = effective_ttl.as_secs().max(1);
            let redis_key = self.redis_key_for_config(&config, tenant_id, &key);
            let envelope = RedisCacheEnvelope::new(value.clone(), ttl_secs, serde_json::json!({}));
            let payload = serde_json::to_vec(&envelope)
                .map_err(|error| mazbri_core::CoreError::Validation(error.to_string()))?;
            pipeline_items.push((redis_key, payload, usize::saturating_from(ttl_secs)));
            l1_items.push((key, value, ttl_secs));
        }

        self.redis
            .set_ex_bytes_multi(&pipeline_items)
            .await
            .map_err(Self::redis_unavailable)?;

        for (key, value, ttl_secs) in l1_items {
            let value_len = value.len();
            let entry = CacheEntry::new(value, ttl_secs, serde_json::json!({}));
            let _ = self.memory_cache.insert(memory_tenant_id, &key, entry);
            add_tenant_size_estimate(tenant_id, i64::saturating_from(value_len));
        }
        recorder.record_success();
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    pub total_entries: u64,
    pub total_size: u64,
    pub expired_entries: u64,
    pub hit_count: u64,
    pub miss_count: u64,
}

impl CacheStats {
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let total = self.hit_count.saturating_add(self.miss_count);
        if total == 0 {
            0.0
        } else {
            mazbri_core::num::u64_to_f64(self.hit_count) / mazbri_core::num::u64_to_f64(total)
        }
    }
}

#[cfg(test)]
mod resolve_config_cache_tests {
    use super::*;

    fn test_cache() -> RedisCache {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").expect("parse redis url");
        // Lazy pool: resolve_config cache-hit path never opens a DB connection.
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        RedisCache::with_client(Arc::new(db), CacheConfig::default(), redis)
    }

    #[tokio::test]
    async fn negative_cache_avoids_second_db_fetch() {
        let cache = test_cache();
        let tenant = "00000000-0000-0000-0000-000000000001";

        // Seed negative cache as if DB said "no row / disabled".
        cache.config_resolve_cache.insert(
            tenant.to_string(),
            CachedTenantConfig {
                config: CacheConfig::default(),
                enabled: false,
                fetched_at: Instant::now(),
            },
        );
        let before = cache.config_db_fetch_count();
        let (_cfg, enabled) = cache.resolve_config(tenant).await.expect("resolve");
        assert!(!enabled, "negative cache must report disabled");
        assert_eq!(
            cache.config_db_fetch_count(),
            before,
            "cache hit must not query Postgres"
        );

        let _ = cache.resolve_config(tenant).await.expect("resolve again");
        assert_eq!(cache.config_db_fetch_count(), before);
    }

    #[tokio::test]
    async fn invalidate_forces_reload_path() {
        let cache = test_cache();
        let tenant = "00000000-0000-0000-0000-000000000002";
        cache.config_resolve_cache.insert(
            tenant.to_string(),
            CachedTenantConfig {
                config: CacheConfig::default(),
                enabled: true,
                fetched_at: Instant::now(),
            },
        );
        assert!(cache.config_resolve_cache.contains_key(tenant));
        cache.invalidate_config_cache(tenant);
        assert!(!cache.config_resolve_cache.contains_key(tenant));
    }

    #[tokio::test]
    async fn clear_tenant_isolates_shared_namespace_and_rejects_wildcards() {
        let cache = test_cache();
        let tenant_a = "00000000-0000-0000-0000-000000000003";
        cache
            .memory_cache
            .insert(
                tenant_a,
                "k1",
                CacheEntry::new(b"v1".to_vec(), 60, serde_json::json!({})),
            )
            .expect("insert tenant l1");
        cache
            .memory_cache
            .insert(
                SHARED_MEMORY_NAMESPACE,
                "shared_k",
                CacheEntry::new(b"sv".to_vec(), 60, serde_json::json!({})),
            )
            .expect("insert shared l1");

        // Wildcard tenant_id must be rejected immediately.
        assert!(cache.clear_tenant_with_count("tenant*").await.is_err());
        assert!(cache.clear_tenant_with_count("tenant?").await.is_err());
        assert!(cache.clear_tenant_with_count("tenant[0]").await.is_err());

        // Unconnected redis fails at scan_match AFTER L1 memory cache was synchronously cleared.
        let _ = cache.clear_tenant_with_count(tenant_a).await;
        assert!(cache.memory_cache.get(tenant_a, "k1").is_none());
        assert!(
            cache
                .memory_cache
                .get(SHARED_MEMORY_NAMESPACE, "shared_k")
                .is_some(),
            "per-tenant clear must NOT wipe __shared__ L1 namespace"
        );

        // Explicit shared clear wipes __shared__.
        let _ = cache.clear_shared_with_count().await;
        assert!(
            cache
                .memory_cache
                .get(SHARED_MEMORY_NAMESPACE, "shared_k")
                .is_none()
        );
    }

    #[test]
    fn parse_api_ttl_rejects_malformed_non_null_json() {
        assert!(parse_api_ttl_json("t1", serde_json::Value::Null).is_ok());
        let ok = parse_api_ttl_json("t1", serde_json::json!({"/v1/a": 30})).expect("valid map");
        assert_eq!(ok.get("/v1/a"), Some(&30));
        assert!(parse_api_ttl_json("t1", serde_json::json!({"bad": "not_a_number"})).is_err());
    }

    #[test]
    fn envelope_computes_remaining_ttl_locally() {
        let env = RedisCacheEnvelope {
            value: STANDARD.encode(b"hello"),
            metadata: serde_json::json!({}),
            created_at: Utc::now() - chrono::Duration::seconds(10),
            ttl_secs: 60,
        };
        let entry = env
            .clone()
            .into_entry_at(Utc::now())
            .expect("decode")
            .expect("not expired");
        assert_eq!(entry.value, b"hello");
        assert!(entry.ttl <= 50 && entry.ttl >= 48);

        let expired = env
            .into_entry_at(Utc::now() + chrono::Duration::seconds(100))
            .expect("decode expired");
        assert!(expired.is_none());
    }

    async fn connect_live_test_cache() -> RedisCache {
        let redis_url = std::env::var("MAZBRI_CACHE_TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379/15".to_string());
        let redis_cfg = mazbri_core::redis::RedisConfig {
            url: redis_url,
            key_prefix: format!("mazbri_test_{}", uuid::Uuid::new_v4().simple()),
            ..mazbri_core::redis::RedisConfig::default()
        };
        let redis = RedisClient::connect_with_config(&redis_cfg)
            .await
            .expect("connect test redis");
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        RedisCache::with_client(Arc::new(db), CacheConfig::default(), redis)
    }

    #[tokio::test]
    #[ignore = "requires live Redis via MAZBRI_CACHE_TEST_REDIS_URL"]
    async fn redis_shared_namespace_unlink_and_pipeline_mget_setex() {
        let cache = connect_live_test_cache().await;

        let tenant_shared = "00000000-0000-0000-0000-000000000101";
        let tenant_iso = "00000000-0000-0000-0000-000000000102";
        cache.config_resolve_cache.insert(
            tenant_shared.to_string(),
            CachedTenantConfig {
                config: CacheConfig {
                    tenant_isolated: false,
                    ..CacheConfig::default()
                },
                enabled: true,
                fetched_at: Instant::now(),
            },
        );
        cache.config_resolve_cache.insert(
            tenant_iso.to_string(),
            CachedTenantConfig {
                config: CacheConfig {
                    tenant_isolated: true,
                    ..CacheConfig::default()
                },
                enabled: true,
                fetched_at: Instant::now(),
            },
        );

        // Pipeline SETEX + MGET round-trip with missing keys.
        cache
            .set_multi(
                tenant_iso,
                vec![
                    (
                        "k1".to_string(),
                        b"v1".to_vec(),
                        std::time::Duration::from_secs(60),
                    ),
                    (
                        "k2".to_string(),
                        b"v2".to_vec(),
                        std::time::Duration::from_secs(60),
                    ),
                ],
            )
            .await
            .expect("set_multi");
        cache.clear_all_memory();
        let multi = cache
            .get_multi(
                tenant_iso,
                &["k1".to_string(), "missing".to_string(), "k2".to_string()],
            )
            .await
            .expect("get_multi");
        assert_eq!(multi.len(), 3);
        assert_eq!(
            multi[0].as_ref().map(|e| e.value.as_slice()),
            Some(b"v1".as_slice())
        );
        assert!(multi[1].is_none());
        assert_eq!(
            multi[2].as_ref().map(|e| e.value.as_slice()),
            Some(b"v2".as_slice())
        );

        // Shared namespace UNLINK clears shared keys without wiping isolated tenant keys.
        cache
            .set_with_endpoint(
                tenant_shared,
                "shared_k",
                b"sv".to_vec(),
                std::time::Duration::from_secs(60),
                None,
            )
            .await
            .expect("set shared");
        let removed_shared = cache
            .clear_tenant_with_count(SHARED_MEMORY_NAMESPACE)
            .await
            .expect("clear shared");
        assert!(removed_shared >= 1);
        assert!(
            cache
                .get(tenant_shared, "shared_k")
                .await
                .expect("get shared")
                .is_none()
        );
        assert_eq!(
            cache
                .get(tenant_iso, "k1")
                .await
                .expect("get iso")
                .map(|e| e.value),
            Some(b"v1".to_vec())
        );

        let _ = cache.clear_tenant_with_count(tenant_iso).await;
    }
}
