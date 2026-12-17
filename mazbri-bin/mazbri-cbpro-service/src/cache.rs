use crate::config::CacheConfig;
use crate::db::{
    DbCacheEntry, LocalCacheEntry, RedisFallbackRepository, SetCacheParams,
    SnapshotColdPgRepository, SnapshotRedisCache, compute_snapshot_redis_ttl_secs,
};
use anyhow::Result;
use lru::LruCache;
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::{
    CachedSnapshotRecord, RpcError, SnapshotLookupRequest, SnapshotLookupResponse, SnapshotPayload,
};
use moka::sync::Cache as MokaCache;
use parking_lot::Mutex;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct SetCacheEntryParams {
    pub key: String,
    pub data: serde_json::Value,
    pub ttl: Option<Duration>,
}

#[derive(Debug, Clone)]
struct L1CacheEntry {
    inner: LocalCacheEntry,
    stored_at: Instant,
    initial_age: Duration,
}

impl L1CacheEntry {
    fn new_fresh(data: serde_json::Value, local_ttl: Duration) -> Self {
        let now = Instant::now();
        Self {
            inner: LocalCacheEntry {
                data,
                created_at: now,
                local_cached_at: now,
                local_ttl,
            },
            stored_at: now,
            initial_age: Duration::ZERO,
        }
    }

    fn from_db_entry(redis_entry: &DbCacheEntry, local_ttl: Duration) -> Self {
        let inner = redis_entry.to_local_entry(local_ttl);
        let stored_at = inner.created_at;
        let initial_age = Duration::from_secs(u64::saturating_from(redis_entry.age_secs()));
        Self {
            inner,
            stored_at,
            initial_age,
        }
    }

    fn is_local_expired(&self) -> bool {
        self.inner.is_local_expired()
    }

    fn to_cache_entry(&self) -> CacheEntry {
        CacheEntry {
            data: self.inner.data.clone(),
            stored_at: self.stored_at,
            initial_age: self.initial_age,
        }
    }
}

pub struct HybridFallbackCache {
    memory: Mutex<LruCache<String, L1CacheEntry>>,
    redis: Option<Arc<RedisFallbackRepository>>,
    max_entries: usize,
    default_ttl: Duration,
    local_cache_ttl: Duration,
    active_count: AtomicUsize,
}

impl HybridFallbackCache {
    pub fn new(config: &CacheConfig, redis: Option<Arc<RedisFallbackRepository>>) -> Self {
        let cap = NonZeroUsize::new(config.max_entries)
            .unwrap_or_else(|| NonZeroUsize::new(100).expect("100 is non-zero"));
        if redis.is_some() {
            info!(
                max_entries = config.max_entries,
                default_ttl_secs = config.default_ttl_secs,
                local_cache_ttl_ms = config.local_cache_ttl_ms,
                "Hybrid fallback cache initialized with Redis persistence"
            );
        } else {
            info!(
                max_entries = config.max_entries,
                default_ttl_secs = config.default_ttl_secs,
                "Fallback cache initialized in memory-only mode"
            );
        }
        Self {
            memory: Mutex::new(LruCache::new(cap)),
            redis,
            max_entries: config.max_entries,
            default_ttl: config.default_ttl(),
            local_cache_ttl: config.local_cache_ttl(),
            active_count: AtomicUsize::new(0),
        }
    }

    pub async fn get(&self, key: &str) -> Option<CacheEntry> {
        {
            let mut cache = self.memory.lock();
            if let Some(local_entry) = cache.get(key)
                && !local_entry.is_local_expired()
            {
                debug!(key = %key, source = "L1_memory", "Cache hit");
                return Some(local_entry.to_cache_entry());
            }
        }
        if let Some(ref redis) = self.redis
            && let Ok(Some(redis_entry)) = redis.get(key).await
            && !redis_entry.is_expired()
        {
            return Some(self.backfill_l1_from_db_entry(key, &redis_entry));
        }
        debug!(key = %key, "Cache miss");
        None
    }

    fn backfill_l1_from_db_entry(&self, key: &str, redis_entry: &DbCacheEntry) -> CacheEntry {
        let l1_entry = L1CacheEntry::from_db_entry(redis_entry, self.local_cache_ttl);
        let out = l1_entry.to_cache_entry();
        let mut cache = self.memory.lock();
        let len_before = cache.len();
        cache.put(key.to_string(), l1_entry);
        if cache.len() > len_before {
            self.active_count.fetch_add(1, Ordering::Relaxed);
        }
        debug!(key = %key, source = "L2_redis", "Cache hit");
        out
    }

    pub async fn set(&self, params: SetCacheEntryParams) {
        let ttl = params.ttl.unwrap_or(self.default_ttl);
        let ttl_secs = i64::saturating_from(ttl.as_secs());
        let l1_entry = L1CacheEntry::new_fresh(params.data.clone(), self.local_cache_ttl);
        {
            let mut cache = self.memory.lock();
            if cache.len() >= self.max_entries {
                Self::evict_expired_locked(&mut cache, &self.active_count);
            }
            let len_before = cache.len();
            let old = cache.put(params.key.clone(), l1_entry);
            if old.is_none() && cache.len() > len_before {
                self.active_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Some(ref redis) = self.redis {
            let db_params = SetCacheParams {
                cache_key: &params.key,
                data: &params.data,
                ttl_secs,
                last_refreshed_at: Some(chrono::Utc::now()),
            };
            if let Err(e) = redis.set(db_params).await {
                warn!(
                    key = %params.key,
                    error = %e,
                    "Failed to store cache entry in Redis"
                );
            }
        }
        debug!(key = %params.key, ttl_secs = ttl_secs, "Cache entry set");
    }

    fn evict_expired_locked(
        cache: &mut LruCache<String, L1CacheEntry>,
        active_count: &AtomicUsize,
    ) {
        let expired_keys: Vec<String> = cache
            .iter()
            .filter(|(_, entry)| entry.is_local_expired())
            .map(|(k, _)| k.clone())
            .collect();
        let evicted = expired_keys.len();
        for key in &expired_keys {
            cache.pop(key);
        }
        if evicted > 0 {
            debug!(
                evicted_count = evicted,
                "Evicted expired entries from memory"
            );
            let new_count = cache.iter().filter(|(_, e)| !e.is_local_expired()).count();
            active_count.store(new_count, Ordering::Relaxed);
        }
    }
}

pub trait SnapshotRedisStore: Send + Sync + 'static {
    fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> impl Future<Output = Result<Option<CachedSnapshotRecord>>> + Send;

    fn set_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
        record: &CachedSnapshotRecord,
        ttl_secs: usize,
    ) -> impl Future<Output = Result<()>> + Send;
}

pub trait SnapshotPgStore: Send + Sync + 'static {
    fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> impl Future<Output = Result<Option<CachedSnapshotRecord>>> + Send;
}

impl SnapshotRedisStore for SnapshotRedisCache {
    async fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> Result<Option<CachedSnapshotRecord>> {
        SnapshotRedisCache::get_snapshot(self, scope_key, product_id, biz_fingerprint).await
    }

    async fn set_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
        record: &CachedSnapshotRecord,
        ttl_secs: usize,
    ) -> Result<()> {
        SnapshotRedisCache::set_snapshot(
            self,
            scope_key,
            product_id,
            biz_fingerprint,
            record,
            ttl_secs,
        )
        .await
    }
}

impl SnapshotPgStore for SnapshotColdPgRepository {
    async fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> Result<Option<CachedSnapshotRecord>> {
        SnapshotColdPgRepository::get_snapshot(self, scope_key, product_id, biz_fingerprint).await
    }
}

#[must_use]
pub fn empty_snapshot_miss(is_expired: bool, error: Option<RpcError>) -> SnapshotLookupResponse {
    SnapshotLookupResponse {
        hit: false,
        is_expired,
        payload: SnapshotPayload::None,
        response_ct: String::new(),
        response_sha256: String::new(),
        upstream_at_unix_ms: 0,
        expires_at_unix_ms: 0,
        error,
    }
}

#[must_use]
pub fn is_record_ready_and_valid(record: &CachedSnapshotRecord) -> bool {
    match record.pdf_status.as_str() {
        "none" => {}
        "ready" => {
            if record.pdf_object_key.as_deref().is_none_or(str::is_empty) {
                return false;
            }
        }
        _ => return false,
    }
    match record.storage_tier.as_str() {
        "inline" => {
            record
                .inline_body
                .as_ref()
                .is_some_and(|bytes| !bytes.is_empty())
                && record.snapshot_object_key.is_none()
        }
        "vault" => {
            record
                .snapshot_object_key
                .as_deref()
                .is_some_and(|key| !key.is_empty())
                && record.inline_body.is_none()
        }
        _ => false,
    }
}

#[must_use]
pub fn evaluate_snapshot_record(
    record: &CachedSnapshotRecord,
    allow_expired_for_fallback: bool,
    now_unix_ms: i64,
) -> SnapshotLookupResponse {
    if !is_record_ready_and_valid(record) {
        return empty_snapshot_miss(false, None);
    }
    let is_expired = now_unix_ms > record.expires_at_unix_ms;
    if is_expired && !allow_expired_for_fallback {
        return empty_snapshot_miss(true, None);
    }
    let payload = match record.storage_tier.as_str() {
        "inline" => SnapshotPayload::Inline {
            sealed_bytes: record.inline_body.clone().unwrap_or_default(),
        },
        "vault" => SnapshotPayload::Vault {
            snapshot_object_key: record.snapshot_object_key.clone(),
            pdf_object_key: record.pdf_object_key.clone(),
        },
        _ => return empty_snapshot_miss(false, None),
    };
    SnapshotLookupResponse {
        hit: true,
        is_expired,
        payload,
        response_ct: record.response_ct.clone(),
        response_sha256: record.response_sha256.clone(),
        upstream_at_unix_ms: record.upstream_at_unix_ms,
        expires_at_unix_ms: record.expires_at_unix_ms,
        error: None,
    }
}

type L1SnapshotKey = (String, String, String);

pub struct TieredSnapshotCache<R, P> {
    l1: MokaCache<L1SnapshotKey, CachedSnapshotRecord>,
    redis: Arc<R>,
    pg: Arc<P>,
    hot_cache_max_ttl_secs: u64,
    fallback_grace_secs: u64,
}

impl<R, P> TieredSnapshotCache<R, P>
where
    R: SnapshotRedisStore,
    P: SnapshotPgStore,
{
    #[must_use]
    pub fn new(config: &CacheConfig, redis: Arc<R>, pg: Arc<P>) -> Self {
        let cap = u64::try_from(config.max_entries.max(1)).unwrap_or(10_000);
        let l1 = MokaCache::builder()
            .max_capacity(cap)
            .time_to_live(config.local_cache_ttl())
            .build();
        Self {
            l1,
            redis,
            pg,
            hot_cache_max_ttl_secs: config.hot_cache_max_ttl_secs.max(1),
            fallback_grace_secs: config.fallback_grace_secs,
        }
    }

    pub async fn get_snapshot(
        &self,
        request: &SnapshotLookupRequest,
        now_unix_ms: i64,
    ) -> SnapshotLookupResponse {
        let l1_key = (
            request.scope_key.clone(),
            request.product_id.clone(),
            request.biz_fingerprint.clone(),
        );
        if let Some(record) = self.l1.get(&l1_key) {
            debug!(
                scope_key = %request.scope_key,
                product_id = %request.product_id,
                source = "L1_moka",
                "Snapshot L1 hit"
            );
            return evaluate_snapshot_record(
                &record,
                request.allow_expired_for_fallback,
                now_unix_ms,
            );
        }

        match self
            .redis
            .get_snapshot(
                &request.scope_key,
                &request.product_id,
                &request.biz_fingerprint,
            )
            .await
        {
            Ok(Some(record)) => {
                if is_record_ready_and_valid(&record) {
                    self.l1.insert(l1_key, record.clone());
                }
                debug!(
                    scope_key = %request.scope_key,
                    product_id = %request.product_id,
                    source = "L2_redis",
                    "Snapshot Redis hit"
                );
                return evaluate_snapshot_record(
                    &record,
                    request.allow_expired_for_fallback,
                    now_unix_ms,
                );
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    scope_key = %request.scope_key,
                    product_id = %request.product_id,
                    error = %error,
                    "Snapshot Redis lookup failed; falling back to PostgreSQL"
                );
            }
        }

        self.lookup_cold_pg_and_backfill(request, l1_key, now_unix_ms)
            .await
    }

    async fn lookup_cold_pg_and_backfill(
        &self,
        request: &SnapshotLookupRequest,
        l1_key: L1SnapshotKey,
        now_unix_ms: i64,
    ) -> SnapshotLookupResponse {
        match self
            .pg
            .get_snapshot(
                &request.scope_key,
                &request.product_id,
                &request.biz_fingerprint,
            )
            .await
        {
            Ok(Some(record)) => {
                if !is_record_ready_and_valid(&record) {
                    return empty_snapshot_miss(false, None);
                }
                if let Some(ttl_secs) = compute_snapshot_redis_ttl_secs(
                    record.expires_at_unix_ms,
                    now_unix_ms,
                    self.fallback_grace_secs,
                    self.hot_cache_max_ttl_secs,
                ) {
                    self.l1.insert(l1_key, record.clone());
                    let redis = Arc::clone(&self.redis);
                    let scope_key = request.scope_key.clone();
                    let product_id = request.product_id.clone();
                    let biz_fingerprint = request.biz_fingerprint.clone();
                    let record_for_backfill = record.clone();
                    tokio::spawn(async move {
                        if let Err(err) = redis
                            .set_snapshot(
                                &scope_key,
                                &product_id,
                                &biz_fingerprint,
                                &record_for_backfill,
                                ttl_secs,
                            )
                            .await
                        {
                            warn!(
                                scope_key = %scope_key,
                                product_id = %product_id,
                                error = %err,
                                "Async Redis backfill on cold PG hit failed"
                            );
                        }
                    });
                }
                debug!(
                    scope_key = %request.scope_key,
                    product_id = %request.product_id,
                    source = "L3_pg",
                    "Snapshot PG cold hit"
                );
                evaluate_snapshot_record(&record, request.allow_expired_for_fallback, now_unix_ms)
            }
            Ok(None) => empty_snapshot_miss(false, None),
            Err(error) => {
                warn!(
                    scope_key = %request.scope_key,
                    product_id = %request.product_id,
                    error = %error,
                    "Snapshot PostgreSQL lookup failed"
                );
                empty_snapshot_miss(
                    false,
                    Some(RpcError::DatabaseError {
                        message: error.to_string(),
                    }),
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub data: serde_json::Value,
    pub stored_at: Instant,
    pub initial_age: Duration,
}

impl CacheEntry {
    #[must_use]
    pub fn age(&self) -> Duration {
        self.initial_age.saturating_add(self.stored_at.elapsed())
    }

    #[must_use]
    pub fn age_secs(&self) -> i64 {
        i64::saturating_from(self.age().as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CacheEntry, HybridFallbackCache, SetCacheEntryParams, SnapshotPgStore, SnapshotRedisStore,
        TieredSnapshotCache,
    };
    use crate::config::CacheConfig;
    use crate::db::{DbCacheEntry, compute_snapshot_redis_ttl_secs};
    use anyhow::Result;
    use bincode::Options;
    use chrono::Utc;
    use mazbri_rpc::{CachedSnapshotRecord, SnapshotLookupRequest, SnapshotPayload};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn backfill_thirty_day_old_entry_never_underflows_and_preserves_age_in_l1() {
        let config = CacheConfig {
            max_entries: 16,
            default_ttl_secs: 86_400 * 60,
            local_cache_ttl_ms: 5_000,
            ..CacheConfig::default()
        };
        let cache = HybridFallbackCache::new(&config, None);
        let now = Utc::now();
        let thirty_days_secs: i64 = 30 * 86_400;
        let db_entry = DbCacheEntry {
            data: serde_json::json!({"ok": true}),
            created_at: now - chrono::TimeDelta::days(30),
            expires_at: now + chrono::TimeDelta::days(30),
        };

        let backfilled = cache.backfill_l1_from_db_entry("tenant:prod:k1", &db_entry);
        assert!(backfilled.age_secs() >= thirty_days_secs);
        assert!(backfilled.age_secs() <= thirty_days_secs + 2);

        let l1_hit = cache
            .get("tenant:prod:k1")
            .await
            .expect("L1 cache should hit within local_cache_ttl");
        assert_eq!(l1_hit.data, serde_json::json!({"ok": true}));
        assert!(l1_hit.age_secs() >= thirty_days_secs);
        assert!(l1_hit.age_secs() <= thirty_days_secs + 2);
    }

    #[tokio::test]
    async fn set_and_get_tracks_monotonic_elapsed_age() {
        let config = CacheConfig {
            max_entries: 8,
            default_ttl_secs: 60,
            local_cache_ttl_ms: 5_000,
            ..CacheConfig::default()
        };
        let cache = HybridFallbackCache::new(&config, None);
        cache
            .set(SetCacheEntryParams {
                key: "k-fresh".to_string(),
                data: serde_json::json!({"v": 1}),
                ttl: Some(Duration::from_secs(60)),
            })
            .await;

        let hit = cache.get("k-fresh").await.expect("L1 hit");
        assert_eq!(hit.initial_age, Duration::ZERO);
        assert!(hit.age() < Duration::from_secs(2));

        let synthetic = CacheEntry {
            data: serde_json::json!(null),
            stored_at: Instant::now(),
            initial_age: Duration::MAX,
        };
        assert_eq!(synthetic.age(), Duration::MAX);
    }

    type MockRedisMap = HashMap<(String, String, String), (Vec<u8>, usize)>;

    #[derive(Default)]
    struct MockRedis {
        entries: Mutex<MockRedisMap>,
        get_calls: AtomicUsize,
        set_calls: AtomicUsize,
    }

    impl SnapshotRedisStore for MockRedis {
        fn get_snapshot(
            &self,
            scope_key: &str,
            product_id: &str,
            biz_fingerprint: &str,
        ) -> impl std::future::Future<Output = Result<Option<CachedSnapshotRecord>>> + Send
        {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            let key = (
                scope_key.to_string(),
                product_id.to_string(),
                biz_fingerprint.to_string(),
            );
            let res = match self.entries.lock().get(&key).cloned() {
                None => Ok(None),
                Some((raw, _)) => bincode::DefaultOptions::new()
                    .deserialize(&raw)
                    .map(Some)
                    .map_err(Into::into),
            };
            std::future::ready(res)
        }

        fn set_snapshot(
            &self,
            scope_key: &str,
            product_id: &str,
            biz_fingerprint: &str,
            record: &CachedSnapshotRecord,
            ttl_secs: usize,
        ) -> impl std::future::Future<Output = Result<()>> + Send {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            let res = match bincode::DefaultOptions::new().serialize(record) {
                Ok(raw) => {
                    self.entries.lock().insert(
                        (
                            scope_key.to_string(),
                            product_id.to_string(),
                            biz_fingerprint.to_string(),
                        ),
                        (raw, ttl_secs),
                    );
                    Ok(())
                }
                Err(e) => Err(e.into()),
            };
            std::future::ready(res)
        }
    }

    #[derive(Default)]
    struct MockPg {
        entries: Mutex<HashMap<(String, String, String), CachedSnapshotRecord>>,
        get_calls: AtomicUsize,
    }

    impl SnapshotPgStore for MockPg {
        fn get_snapshot(
            &self,
            scope_key: &str,
            product_id: &str,
            biz_fingerprint: &str,
        ) -> impl std::future::Future<Output = Result<Option<CachedSnapshotRecord>>> + Send
        {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            let rec = self
                .entries
                .lock()
                .get(&(
                    scope_key.to_string(),
                    product_id.to_string(),
                    biz_fingerprint.to_string(),
                ))
                .cloned();
            std::future::ready(Ok(rec))
        }
    }

    fn inline_record(pdf_status: &str, expires_at_unix_ms: i64) -> CachedSnapshotRecord {
        CachedSnapshotRecord {
            storage_tier: "inline".to_string(),
            inline_body: Some(b"MZPV\x01\x00\x00compressed".to_vec()),
            snapshot_object_key: None,
            pdf_object_key: None,
            pdf_status: pdf_status.to_string(),
            response_ct: "application/json".to_string(),
            response_sha256: "a".repeat(64),
            upstream_at_unix_ms: 1_000_000,
            expires_at_unix_ms,
        }
    }

    #[test]
    fn compute_snapshot_redis_ttl_caps_and_enforces_grace() {
        let now = 1_000_000_000_i64;
        assert_eq!(
            compute_snapshot_redis_ttl_secs(now + 90 * 86_400 * 1_000, now, 86_400, 86_400),
            Some(86_400)
        );
        assert_eq!(
            compute_snapshot_redis_ttl_secs(now + 60_000, now, 30, 86_400),
            Some(90)
        );
        assert_eq!(
            compute_snapshot_redis_ttl_secs(now - 100_000, now, 86_400, 86_400),
            Some(86_300)
        );
        assert_eq!(
            compute_snapshot_redis_ttl_secs(now - 90_000_000, now, 86_400, 86_400),
            None
        );
    }

    #[tokio::test]
    async fn tiered_lookup_blocks_pending_failed_and_invalid_tiers() {
        let redis = Arc::new(MockRedis::default());
        let pg = Arc::new(MockPg::default());
        let cfg = CacheConfig {
            max_entries: 64,
            default_ttl_secs: 300,
            local_cache_ttl_ms: 5_000,
            hot_cache_max_ttl_secs: 86_400,
            fallback_grace_secs: 86_400,
        };
        let tiered = TieredSnapshotCache::new(&cfg, Arc::clone(&redis), Arc::clone(&pg));
        let now = 2_000_000_000_i64;

        for (fp, status) in [("fp_pending", "pending"), ("fp_failed", "failed")] {
            pg.entries.lock().insert(
                ("__shared__".into(), "8001".into(), fp.into()),
                CachedSnapshotRecord {
                    storage_tier: "vault".into(),
                    inline_body: None,
                    snapshot_object_key: Some(format!(
                        "v1/snapshots/__shared__/8001/{fp}/sha.mzpv"
                    )),
                    pdf_object_key: None,
                    pdf_status: status.into(),
                    response_ct: "application/json".into(),
                    response_sha256: "b".repeat(64),
                    upstream_at_unix_ms: now - 1_000,
                    expires_at_unix_ms: now + 60_000,
                },
            );
            let resp = tiered
                .get_snapshot(
                    &SnapshotLookupRequest {
                        scope_key: "__shared__".into(),
                        product_id: "8001".into(),
                        biz_fingerprint: fp.into(),
                        allow_expired_for_fallback: true,
                    },
                    now,
                )
                .await;
            assert!(!resp.hit, "{fp} must be blocked");
            assert_eq!(resp.payload, SnapshotPayload::None);
        }
        tokio::task::yield_now().await;
        assert_eq!(redis.set_calls.load(Ordering::SeqCst), 0);

        pg.entries.lock().insert(
            ("t1".into(), "8001".into(), "fp_bad_inline".into()),
            CachedSnapshotRecord {
                inline_body: Some(Vec::new()),
                ..inline_record("none", now + 60_000)
            },
        );
        let bad_resp = tiered
            .get_snapshot(
                &SnapshotLookupRequest {
                    scope_key: "t1".into(),
                    product_id: "8001".into(),
                    biz_fingerprint: "fp_bad_inline".into(),
                    allow_expired_for_fallback: false,
                },
                now,
            )
            .await;
        assert!(!bad_resp.hit);
    }

    #[tokio::test]
    async fn tiered_lookup_backfills_l1_redis_and_enforces_expiry() {
        let redis = Arc::new(MockRedis::default());
        let pg = Arc::new(MockPg::default());
        let cfg = CacheConfig {
            max_entries: 64,
            default_ttl_secs: 300,
            local_cache_ttl_ms: 5_000,
            hot_cache_max_ttl_secs: 86_400,
            fallback_grace_secs: 86_400,
        };
        let tiered = TieredSnapshotCache::new(&cfg, Arc::clone(&redis), Arc::clone(&pg));
        let now = 2_000_000_000_i64;

        pg.entries.lock().insert(
            ("t1".into(), "8001".into(), "fp_ok".into()),
            inline_record("none", now + 30_000),
        );
        let cold_resp = tiered
            .get_snapshot(
                &SnapshotLookupRequest {
                    scope_key: "t1".into(),
                    product_id: "8001".into(),
                    biz_fingerprint: "fp_ok".into(),
                    allow_expired_for_fallback: false,
                },
                now,
            )
            .await;
        assert!(cold_resp.hit);
        assert!(!cold_resp.is_expired);
        assert!(matches!(cold_resp.payload, SnapshotPayload::Inline { .. }));

        for _ in 0..20 {
            if redis.set_calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(redis.set_calls.load(Ordering::SeqCst), 1);
        assert!(
            redis
                .entries
                .lock()
                .contains_key(&("t1".into(), "8001".into(), "fp_ok".into()))
        );

        let redis_gets_before = redis.get_calls.load(Ordering::SeqCst);
        let pg_gets_before = pg.get_calls.load(Ordering::SeqCst);
        let l1_resp = tiered
            .get_snapshot(
                &SnapshotLookupRequest {
                    scope_key: "t1".into(),
                    product_id: "8001".into(),
                    biz_fingerprint: "fp_ok".into(),
                    allow_expired_for_fallback: false,
                },
                now,
            )
            .await;
        assert!(l1_resp.hit);
        assert_eq!(redis.get_calls.load(Ordering::SeqCst), redis_gets_before);
        assert_eq!(pg.get_calls.load(Ordering::SeqCst), pg_gets_before);

        let expired_now = now + 60_000;
        let denied = tiered
            .get_snapshot(
                &SnapshotLookupRequest {
                    scope_key: "t1".into(),
                    product_id: "8001".into(),
                    biz_fingerprint: "fp_ok".into(),
                    allow_expired_for_fallback: false,
                },
                expired_now,
            )
            .await;
        assert!(!denied.hit);
        assert!(denied.is_expired);

        let fallback = tiered
            .get_snapshot(
                &SnapshotLookupRequest {
                    scope_key: "t1".into(),
                    product_id: "8001".into(),
                    biz_fingerprint: "fp_ok".into(),
                    allow_expired_for_fallback: true,
                },
                expired_now,
            )
            .await;
        assert!(fallback.hit);
        assert!(fallback.is_expired);
    }
}
