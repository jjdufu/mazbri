use super::cache::{CacheEntry, MemoryCache};
use super::config::CacheConfig;
use super::metrics::{
    CacheOperationRecorder, clear_all_tenant_size_estimates, get_tenant_size_estimate,
    reset_tenant_size_estimate,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use mazbri_core::CoreError;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::{RedisClient, RedisScript, sha256_hex};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::BuildHasher;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::Instrument;
use uuid::Uuid;

pub const SHARED_MEMORY_NAMESPACE: &str = "__shared__";
pub const KEY_INVALIDATION_PREFIX: &str = "__del__:";

/// Short TTL for per-tenant `cache_configs` resolution (including negative cache).
const CONFIG_RESOLVE_CACHE_TTL: Duration = Duration::from_secs(30);
const CONFIG_RESOLVE_MAX_STALE_WINDOW: Duration = Duration::from_secs(300);
const CONFIG_RESOLVE_COLD_WAIT_BUDGET: Duration = Duration::from_millis(150);
const CONFIG_RESOLVE_BG_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const CONFIG_RESOLVE_TRANSIENT_COOLDOWN: Duration = Duration::from_secs(2);
const CONFIG_RESOLVE_INVALID_DATA_COOLDOWN: Duration = Duration::from_secs(30);

/// Upper bound for in-process L1 memory cache capacity when `max_cache_size` is large.
const MAX_L1_MEMORY_CAPACITY_BYTES: u64 = 256 * 1024 * 1024;

/// 原子更新租户级 Redis 缓存配额索引：懒清理最多 256 条已到期键、扣除同 Key 覆盖前字节数、校验 `max_cache_size`。
static REDIS_QUOTA_RESERVE_SCRIPT: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
local exp_key = KEYS[1]
local sizes_key = KEYS[2]
local total_key = KEYS[3]
local member = ARGV[1]
local new_size = tonumber(ARGV[2])
local now_ts = tonumber(ARGV[3])
local exp_ts = tonumber(ARGV[4])
local max_size = tonumber(ARGV[5])
local index_ttl = tonumber(ARGV[6])

local total = tonumber(redis.call('GET', total_key) or '0')
local expired = redis.call('ZRANGEBYSCORE', exp_key, '-inf', now_ts, 'LIMIT', 0, 256)
if #expired > 0 then
    for _, m in ipairs(expired) do
        local sz = tonumber(redis.call('HGET', sizes_key, m) or '0')
        total = total - sz
    end
    redis.call('ZREM', exp_key, unpack(expired))
    redis.call('HDEL', sizes_key, unpack(expired))
    if total < 0 then total = 0 end
end

local prev_size = tonumber(redis.call('HGET', sizes_key, member) or '0')
local next_total = total - prev_size + new_size
if next_total < 0 then next_total = new_size end

if max_size > 0 and next_total > max_size then
    redis.call('SET', total_key, tostring(total))
    return -1
end

redis.call('ZADD', exp_key, exp_ts, member)
redis.call('HSET', sizes_key, member, tostring(new_size))
redis.call('SET', total_key, tostring(next_total))
if index_ttl > 0 then
    redis.call('EXPIRE', exp_key, index_ttl)
    redis.call('EXPIRE', sizes_key, index_ttl)
    redis.call('EXPIRE', total_key, index_ttl)
end
return next_total
",
    )
});

/// 从租户级 Redis 缓存配额索引中摘除已删除键并扣减字节计数。
static REDIS_QUOTA_REMOVE_SCRIPT: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
local exp_key = KEYS[1]
local sizes_key = KEYS[2]
local total_key = KEYS[3]
local member = ARGV[1]

local prev_size = tonumber(redis.call('HGET', sizes_key, member) or '0')
redis.call('ZREM', exp_key, member)
redis.call('HDEL', sizes_key, member)
if prev_size > 0 then
    local total = tonumber(redis.call('GET', total_key) or '0') - prev_size
    if total < 0 then total = 0 end
    redis.call('SET', total_key, tostring(total))
    return total
end
return 0
",
    )
});

#[derive(Clone)]
struct CachedTenantConfig {
    config: CacheConfig,
    enabled: bool,
    refreshed_at: Instant,
    ttl: Duration,
    epoch: u64,
    force_stale: bool,
}

#[derive(Debug, Clone)]
enum ConfigFetchError {
    Transient(String),
    InvalidData(String),
}

impl ConfigFetchError {
    fn into_core_error(self) -> CoreError {
        match self {
            Self::Transient(msg) => CoreError::service_unavailable(msg),
            Self::InvalidData(msg) => CoreError::Config(msg),
        }
    }
}

type ConfigFetchFuture =
    Pin<Box<dyn Future<Output = Result<(CacheConfig, bool), ConfigFetchError>> + Send>>;

trait TenantConfigFetcher: Send + Sync {
    fn fetch(&self, tenant_id: String) -> ConfigFetchFuture;
}

struct PgTenantConfigFetcher {
    db: Arc<PgPool>,
    default_config: Arc<CacheConfig>,
    db_fetches: Arc<AtomicU64>,
}

impl TenantConfigFetcher for PgTenantConfigFetcher {
    fn fetch(&self, tenant_id: String) -> ConfigFetchFuture {
        let db = Arc::clone(&self.db);
        let default_config = Arc::clone(&self.default_config);
        let db_fetches = Arc::clone(&self.db_fetches);
        Box::pin(async move {
            db_fetches.fetch_add(1, Ordering::Relaxed);
            let Ok(tenant_uuid) = Uuid::parse_str(&tenant_id) else {
                return Ok(((*default_config).clone(), true));
            };
            let row = sqlx::query(
                r"
                SELECT enabled, default_ttl, max_cache_size, api_ttl, tenant_isolated
                FROM cache_configs
                WHERE tenant_id = $1
                ",
            )
            .bind(tenant_uuid)
            .fetch_optional(&*db)
            .await
            .map_err(|err| ConfigFetchError::Transient(err.to_string()))?;

            let Some(row) = row else {
                return Ok(((*default_config).clone(), false));
            };
            let enabled: bool = row
                .try_get("enabled")
                .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            let default_ttl: i32 = row
                .try_get("default_ttl")
                .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            let max_cache_size: i64 = row
                .try_get("max_cache_size")
                .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            let raw_api_ttl: Option<serde_json::Value> = row
                .try_get("api_ttl")
                .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            let tenant_isolated: bool = row
                .try_get("tenant_isolated")
                .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            let api_ttl_map =
                parse_api_ttl_json(&tenant_id, raw_api_ttl.unwrap_or(serde_json::Value::Null))
                    .map_err(|err| ConfigFetchError::InvalidData(err.to_string()))?;
            Ok((
                CacheConfig {
                    default_ttl: u64::saturating_from(default_ttl),
                    max_cache_size: u64::saturating_from(max_cache_size.max(0)),
                    max_entry_size: default_config.max_entry_size,
                    api_ttl: api_ttl_map,
                    tenant_isolated,
                },
                enabled,
            ))
        })
    }
}

struct ConfigInflightSlot {
    slot_id: u64,
    soft_invalidated: bool,
    rx: watch::Receiver<Option<Result<(CacheConfig, bool), ConfigFetchError>>>,
}

#[derive(Clone, Copy)]
struct ConfigResolverTimings {
    base_ttl: Duration,
    max_stale_window: Duration,
    cold_wait_budget: Duration,
    bg_hard_timeout: Duration,
    transient_cooldown: Duration,
    invalid_data_cooldown: Duration,
}

impl Default for ConfigResolverTimings {
    fn default() -> Self {
        Self {
            base_ttl: CONFIG_RESOLVE_CACHE_TTL,
            max_stale_window: CONFIG_RESOLVE_MAX_STALE_WINDOW,
            cold_wait_budget: CONFIG_RESOLVE_COLD_WAIT_BUDGET,
            bg_hard_timeout: CONFIG_RESOLVE_BG_HARD_TIMEOUT,
            transient_cooldown: CONFIG_RESOLVE_TRANSIENT_COOLDOWN,
            invalid_data_cooldown: CONFIG_RESOLVE_INVALID_DATA_COOLDOWN,
        }
    }
}

struct ConfigResolveInner {
    fetcher: Arc<dyn TenantConfigFetcher>,
    entries: moka::sync::Cache<String, CachedTenantConfig>,
    cooldown_until: moka::sync::Cache<String, Instant>,
    inflight: Mutex<HashMap<String, ConfigInflightSlot>>,
    global_epoch: AtomicU64,
    next_slot_id: AtomicU64,
    hasher: RandomState,
    timings: ConfigResolverTimings,
}

impl ConfigResolveInner {
    fn compute_jittered_ttl(&self, key: &str) -> Duration {
        let base_ms = u64::try_from(self.timings.base_ttl.as_millis()).unwrap_or(u64::MAX);
        if base_ms <= 1_000 {
            return self.timings.base_ttl.max(Duration::from_millis(1));
        }
        let span = (base_ms * 3) / 10;
        let offset = if span == 0 {
            0
        } else {
            self.hasher.hash_one(key) % (span + 1)
        };
        let min_ms = base_ms.saturating_sub(span / 2);
        Duration::from_millis(min_ms.saturating_add(offset).max(1_000))
    }
}

struct ConfigCleanupGuard {
    inner: Arc<ConfigResolveInner>,
    tenant_id: String,
    slot_id: u64,
    tx: watch::Sender<Option<Result<(CacheConfig, bool), ConfigFetchError>>>,
    sent: bool,
}

impl Drop for ConfigCleanupGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.tenant_id)
                .is_some_and(|slot| slot.slot_id == self.slot_id)
            {
                map.remove(&self.tenant_id);
            }
        }
        if !self.sent {
            let _ = self.tx.send(Some(Err(ConfigFetchError::Transient(
                "cancelled".to_string(),
            ))));
        }
    }
}

#[derive(Clone)]
struct ConfigResolveCache {
    inner: Arc<ConfigResolveInner>,
}

impl ConfigResolveCache {
    fn new(fetcher: Arc<dyn TenantConfigFetcher>, timings: ConfigResolverTimings) -> Self {
        Self {
            inner: Arc::new(ConfigResolveInner {
                fetcher,
                entries: moka::sync::Cache::builder().max_capacity(10_000).build(),
                cooldown_until: moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_idle(Duration::from_secs(60))
                    .build(),
                inflight: Mutex::new(HashMap::new()),
                global_epoch: AtomicU64::new(1),
                next_slot_id: AtomicU64::new(1),
                hasher: RandomState::new(),
                timings,
            }),
        }
    }

    fn mark_all_stale(&self) {
        self.inner.global_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn mark_tenant_stale(&self, tenant_id: &str) {
        let mut map = self
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = map.get_mut(tenant_id) {
            slot.soft_invalidated = true;
        }
        if let Some(mut entry) = self.inner.entries.get(tenant_id) {
            entry.force_stale = true;
            self.inner.entries.insert(tenant_id.to_string(), entry);
        }
    }

    #[cfg(test)]
    fn seed_for_test(&self, tenant_id: &str, config: CacheConfig, enabled: bool) {
        let epoch = self.inner.global_epoch.load(Ordering::Acquire);
        self.inner.entries.insert(
            tenant_id.to_string(),
            CachedTenantConfig {
                config,
                enabled,
                refreshed_at: Instant::now(),
                ttl: self.inner.timings.base_ttl,
                epoch,
                force_stale: false,
            },
        );
    }

    #[cfg(test)]
    fn is_entry_fresh(&self, tenant_id: &str) -> bool {
        let current_epoch = self.inner.global_epoch.load(Ordering::Acquire);
        self.inner.entries.get(tenant_id).is_some_and(|entry| {
            !entry.force_stale
                && entry.epoch >= current_epoch
                && entry.refreshed_at.elapsed() < entry.ttl
        })
    }

    async fn resolve(&self, tenant_id: &str) -> Result<(CacheConfig, bool), CoreError> {
        let current_epoch = self.inner.global_epoch.load(Ordering::Acquire);
        if let Some(entry) = self.inner.entries.get(tenant_id) {
            let soft_invalidated = entry.force_stale || entry.epoch < current_epoch;
            let elapsed = entry.refreshed_at.elapsed();
            if !soft_invalidated && elapsed < entry.ttl {
                return Ok((entry.config, entry.enabled));
            }
            let within_stale = elapsed < entry.ttl + self.inner.timings.max_stale_window;
            let shared_soft_invalidated = soft_invalidated && !entry.config.tenant_isolated;
            if within_stale && !shared_soft_invalidated {
                let in_cooldown = self
                    .inner
                    .cooldown_until
                    .get(tenant_id)
                    .is_some_and(|until| Instant::now() < until);
                if !in_cooldown {
                    let _ = self.spawn_refresh_singleflight(tenant_id);
                }
                return Ok((entry.config, entry.enabled));
            }
        }

        if self
            .inner
            .cooldown_until
            .get(tenant_id)
            .is_some_and(|until| Instant::now() < until)
        {
            return Err(CoreError::service_unavailable(
                "cache_configs lookup in cooldown".to_string(),
            ));
        }

        let mut rx = self.spawn_refresh_singleflight(tenant_id);
        match tokio::time::timeout(
            self.inner.timings.cold_wait_budget,
            rx.wait_for(Option::is_some),
        )
        .await
        {
            Ok(Ok(res)) => match res.as_ref() {
                Some(Ok(resolved)) => Ok(resolved.clone()),
                Some(Err(err)) => Err(err.clone().into_core_error()),
                None => Err(CoreError::service_unavailable(
                    "cache_configs lookup returned empty".to_string(),
                )),
            },
            Ok(Err(_)) => Err(CoreError::service_unavailable(
                "cache_configs lookup channel closed".to_string(),
            )),
            Err(_) => Err(CoreError::service_unavailable(format!(
                "cache_configs lookup exceeded {}ms wait budget",
                self.inner.timings.cold_wait_budget.as_millis()
            ))),
        }
    }

    fn spawn_refresh_singleflight(
        &self,
        tenant_id: &str,
    ) -> watch::Receiver<Option<Result<(CacheConfig, bool), ConfigFetchError>>> {
        let (slot_id, captured_epoch, tx, rx) = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(tenant_id) {
                return existing.rx.clone();
            }
            let slot_id = self.inner.next_slot_id.fetch_add(1, Ordering::Relaxed);
            let captured_epoch = self.inner.global_epoch.load(Ordering::Acquire);
            let (tx, rx) = watch::channel(None);
            map.insert(
                tenant_id.to_string(),
                ConfigInflightSlot {
                    slot_id,
                    soft_invalidated: false,
                    rx: rx.clone(),
                },
            );
            (slot_id, captured_epoch, tx, rx)
        };

        let guard = ConfigCleanupGuard {
            inner: Arc::clone(&self.inner),
            tenant_id: tenant_id.to_string(),
            slot_id,
            tx,
            sent: false,
        };
        let tenant_owned = tenant_id.to_string();
        let bg_timeout = self.inner.timings.bg_hard_timeout;
        let span = tracing::info_span!(
            parent: None,
            "cache.config_resolve",
            tenant_id = %tenant_owned
        );

        tokio::spawn(
            run_config_resolve_refresh_task(
                guard,
                tenant_owned,
                slot_id,
                captured_epoch,
                bg_timeout,
            )
            .instrument(span),
        );

        rx
    }
}

async fn run_config_resolve_refresh_task(
    mut guard: ConfigCleanupGuard,
    tenant_owned: String,
    slot_id: u64,
    captured_epoch: u64,
    bg_timeout: Duration,
) {
    let fetcher = Arc::clone(&guard.inner.fetcher);
    match tokio::time::timeout(bg_timeout, fetcher.fetch(tenant_owned.clone())).await {
        Ok(Ok((config, enabled))) => {
            let mut written = false;
            {
                let mut map = guard
                    .inner
                    .inflight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = map.get(&tenant_owned)
                    && slot.slot_id == slot_id
                {
                    let slot_soft_inv = slot.soft_invalidated;
                    map.remove(&tenant_owned);
                    let current_epoch = guard.inner.global_epoch.load(Ordering::Acquire);
                    let is_stale = slot_soft_inv || captured_epoch < current_epoch;
                    if guard
                        .inner
                        .entries
                        .get(&tenant_owned)
                        .is_none_or(|e| e.epoch <= captured_epoch)
                    {
                        let ttl = guard.inner.compute_jittered_ttl(&tenant_owned);
                        guard.inner.entries.insert(
                            tenant_owned.clone(),
                            CachedTenantConfig {
                                config: config.clone(),
                                enabled,
                                refreshed_at: Instant::now(),
                                ttl,
                                epoch: captured_epoch,
                                force_stale: is_stale,
                            },
                        );
                    }
                    guard.inner.cooldown_until.invalidate(&tenant_owned);
                    written = true;
                }
            }
            guard.sent = true;
            if written {
                let _ = guard.tx.send(Some(Ok((config, enabled))));
            } else {
                let _ = guard.tx.send(Some(Err(ConfigFetchError::Transient(
                    "evicted".to_string(),
                ))));
            }
        }
        Ok(Err(err @ ConfigFetchError::InvalidData(_))) => {
            let cooldown = guard.inner.timings.invalid_data_cooldown;
            tracing::error!(
                tenant_id = %tenant_owned,
                error = ?err,
                "cache_configs resolve encountered invalid data; keeping previous snapshot"
            );
            finish_config_fetch_error(&mut guard, &tenant_owned, slot_id, cooldown, err);
        }
        Ok(Err(err @ ConfigFetchError::Transient(_))) => {
            let cooldown = guard.inner.timings.transient_cooldown;
            tracing::warn!(
                tenant_id = %tenant_owned,
                error = ?err,
                "cache_configs resolve failed; entering transient cooldown"
            );
            finish_config_fetch_error(&mut guard, &tenant_owned, slot_id, cooldown, err);
        }
        Err(_elapsed) => {
            let cooldown = guard.inner.timings.transient_cooldown;
            let err = ConfigFetchError::Transient(format!(
                "cache_configs DB query timed out after {}ms",
                bg_timeout.as_millis()
            ));
            tracing::warn!(
                tenant_id = %tenant_owned,
                timeout_ms = bg_timeout.as_millis(),
                "cache_configs resolve timed out; entering transient cooldown"
            );
            finish_config_fetch_error(&mut guard, &tenant_owned, slot_id, cooldown, err);
        }
    }
}

fn finish_config_fetch_error(
    guard: &mut ConfigCleanupGuard,
    tenant_id: &str,
    slot_id: u64,
    cooldown: Duration,
    err: ConfigFetchError,
) {
    {
        let mut map = guard
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map
            .get(tenant_id)
            .is_some_and(|slot| slot.slot_id == slot_id)
        {
            map.remove(tenant_id);
            guard
                .inner
                .cooldown_until
                .insert(tenant_id.to_string(), Instant::now() + cooldown);
        }
    }
    guard.sent = true;
    let _ = guard.tx.send(Some(Err(err)));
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
    memory_cache: Arc<MemoryCache>,
    redis: RedisClient,
    /// Bounded SWR + detached singleflight resolver for per-tenant `cache_configs`.
    config_resolve_cache: ConfigResolveCache,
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
        let default_config = Arc::new(config);
        let config_db_fetches = Arc::new(AtomicU64::new(0));
        let fetcher: Arc<dyn TenantConfigFetcher> = Arc::new(PgTenantConfigFetcher {
            db,
            default_config,
            db_fetches: Arc::clone(&config_db_fetches),
        });
        Self {
            memory_cache,
            redis,
            config_resolve_cache: ConfigResolveCache::new(
                fetcher,
                ConfigResolverTimings::default(),
            ),
            config_db_fetches,
            hit_count: Arc::new(AtomicU64::new(0)),
            miss_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Soft-invalidate a tenant's resolved `cache_configs` snapshot so the next call refreshes.
    pub fn invalidate_config_cache(&self, tenant_id: &str) {
        self.config_resolve_cache.mark_tenant_stale(tenant_id);
    }

    /// Clears all in-process L1 entries and soft-invalidates resolved tenant config snapshots.
    pub fn clear_all_memory(&self) {
        self.config_resolve_cache.mark_all_stale();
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
        self.config_resolve_cache.resolve(tenant_id).await
    }

    fn redis_key_parts_for_config(
        &self,
        config: &CacheConfig,
        tenant_id: &str,
        key: &str,
    ) -> (String, String, String) {
        let (ns, cache_key) = if config.tenant_isolated {
            (tenant_id, key.to_string())
        } else {
            (SHARED_MEMORY_NAMESPACE, format!("shared:{key}"))
        };
        let member = sha256_hex(&cache_key);
        let full_key = format!("{}:cache:{ns}:{member}", self.redis.key_prefix());
        (ns.to_string(), member, full_key)
    }

    fn redis_key_for_config(&self, config: &CacheConfig, tenant_id: &str, key: &str) -> String {
        self.redis_key_parts_for_config(config, tenant_id, key).2
    }

    fn quota_index_keys(&self, namespace: &str) -> [String; 3] {
        let prefix = self.redis.key_prefix();
        [
            format!("{prefix}:cache:quota:{{{namespace}}}:exp"),
            format!("{prefix}:cache:quota:{{{namespace}}}:sizes"),
            format!("{prefix}:cache:quota:{{{namespace}}}:total"),
        ]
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
        let quota_keys = self.quota_index_keys(SHARED_MEMORY_NAMESPACE);
        let _ = self.redis.unlink_multiple(&quota_keys).await;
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
        if !trimmed.is_empty() {
            let quota_keys = self.quota_index_keys(trimmed);
            let _ = self.redis.unlink_multiple(&quota_keys).await;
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
        let value_len = value.len() as u64;
        if config.max_cache_size > 0 && value_len > config.max_cache_size {
            recorder.record_error();
            return Err(mazbri_core::CoreError::Validation(format!(
                "租户缓存配额不足 ({value_len} bytes > max_cache_size {} bytes)",
                config.max_cache_size
            )));
        }
        let ttl_secs = effective_ttl.as_secs().max(1);
        let (ns, member, _) = self.redis_key_parts_for_config(&config, tenant_id, key);
        let now_secs = Utc::now().timestamp();
        let exp_secs = now_secs.saturating_add(i64::saturating_from(ttl_secs));
        let index_ttl = ttl_secs.max(3600);
        let quota_keys = self.quota_index_keys(&ns);
        let quota_args = [
            member,
            value_len.to_string(),
            now_secs.to_string(),
            exp_secs.to_string(),
            config.max_cache_size.to_string(),
            index_ttl.to_string(),
        ];
        let reserved = self
            .redis
            .invoke_script_i64(&REDIS_QUOTA_RESERVE_SCRIPT, &quota_keys, &quota_args)
            .await
            .map_err(Self::redis_unavailable)?;
        if reserved < 0 {
            recorder.record_error();
            return Err(mazbri_core::CoreError::Validation(format!(
                "租户缓存配额已满 (max_cache_size: {} bytes)",
                config.max_cache_size
            )));
        }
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
        let entry = CacheEntry::new(value, ttl_secs, serde_json::json!({}));
        let _ = self.memory_cache.insert(memory_tenant_id, key, entry);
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

impl RedisCache {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get(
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set(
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn delete(&self, tenant_id: &str, key: &str) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("delete");
        let _timer = recorder.start_timer();
        let (config, _) = self.resolve_config(tenant_id).await?;
        let (ns, member, redis_key) = self.redis_key_parts_for_config(&config, tenant_id, key);
        let memory_tenant_id = Self::memory_namespace(&config, tenant_id);
        let _ = self.memory_cache.remove(memory_tenant_id, key);
        let _ = self
            .redis
            .del(&redis_key)
            .await
            .map_err(Self::redis_unavailable)?;
        let quota_keys = self.quota_index_keys(&ns);
        let _ = self
            .redis
            .invoke_script_i64(&REDIS_QUOTA_REMOVE_SCRIPT, &quota_keys, &[member])
            .await;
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn clear_tenant(&self, tenant_id: &str) -> Result<(), mazbri_core::CoreError> {
        let recorder = CacheOperationRecorder::new("clear_tenant");
        let deleted = self.clear_tenant_with_count(tenant_id).await?;
        if deleted > 0 {
            recorder.record_success();
        } else {
            recorder.record_not_found();
        }
        Ok(())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn exists(&self, tenant_id: &str, key: &str) -> Result<bool, mazbri_core::CoreError> {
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_multi(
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

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_multi(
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
            let entry = CacheEntry::new(value, ttl_secs, serde_json::json!({}));
            let _ = self.memory_cache.insert(memory_tenant_id, &key, entry);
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
        cache
            .config_resolve_cache
            .seed_for_test(tenant, CacheConfig::default(), false);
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
        cache
            .config_resolve_cache
            .seed_for_test(tenant, CacheConfig::default(), true);
        assert!(cache.config_resolve_cache.is_entry_fresh(tenant));
        cache.invalidate_config_cache(tenant);
        assert!(!cache.config_resolve_cache.is_entry_fresh(tenant));
    }

    #[tokio::test]
    async fn config_resolve_singleflight_coalesces_and_swr_refreshes() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        struct FnConfigFetcher<F>(F);
        impl<F, Fut> TenantConfigFetcher for FnConfigFetcher<F>
        where
            F: Fn(String) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<(CacheConfig, bool), ConfigFetchError>> + Send + 'static,
        {
            fn fetch(&self, tenant_id: String) -> ConfigFetchFuture {
                Box::pin((self.0)(tenant_id))
            }
        }

        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn TenantConfigFetcher> = Arc::new(FnConfigFetcher({
            let gate = Arc::clone(&gate);
            let calls = Arc::clone(&calls);
            move |_tid| {
                let gate = Arc::clone(&gate);
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        gate.notified().await;
                        return Ok((
                            CacheConfig {
                                default_ttl: 60,
                                ..CacheConfig::default()
                            },
                            true,
                        ));
                    }
                    Ok((
                        CacheConfig {
                            default_ttl: 120,
                            ..CacheConfig::default()
                        },
                        true,
                    ))
                })
            }
        }));
        let resolver = ConfigResolveCache::new(
            fetcher,
            ConfigResolverTimings {
                cold_wait_budget: Duration::from_millis(60),
                ..ConfigResolverTimings::default()
            },
        );
        let mut handles = Vec::new();
        for _ in 0..20 {
            let r = resolver.clone();
            handles.push(tokio::spawn(async move { r.resolve("t1").await }));
        }
        for h in handles {
            assert!(h.await.expect("join").is_err(), "cold budget timeout");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (cfg, enabled) = resolver.resolve("t1").await.expect("warmed");
        assert!(enabled);
        assert_eq!(cfg.default_ttl, 60);

        resolver.mark_tenant_stale("t1");
        let (stale_cfg, _) = resolver.resolve("t1").await.expect("swr hit");
        assert_eq!(stale_cfg.default_ttl, 60);
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (fresh_cfg, _) = resolver.resolve("t1").await.expect("refreshed");
        assert_eq!(fresh_cfg.default_ttl, 120);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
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
        cache.config_resolve_cache.seed_for_test(
            tenant_shared,
            CacheConfig {
                tenant_isolated: false,
                ..CacheConfig::default()
            },
            true,
        );
        cache.config_resolve_cache.seed_for_test(
            tenant_iso,
            CacheConfig {
                tenant_isolated: true,
                ..CacheConfig::default()
            },
            true,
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
