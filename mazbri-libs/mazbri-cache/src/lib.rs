mod cache;
mod config;
mod metrics;
mod store;
mod ttl;
pub use cache::{Cache, CacheEntry, MemoryCache};
pub use config::CacheConfig;
pub use mazbri_core::{CoreError, Result};
pub use metrics::{
    CACHE_ENTRIES, CACHE_MEMORY_BYTES, CacheOperationRecorder, EvictionRecorder,
    register_cache_metrics,
};
use sqlx::PgPool;
use std::sync::Arc;
pub use store::{CacheStats, KEY_INVALIDATION_PREFIX, RedisCache, SHARED_MEMORY_NAMESPACE};
pub use ttl::TtlManager;

#[derive(Clone)]
pub struct CacheService {
    db: Arc<PgPool>,
    config: Arc<CacheConfig>,
    cache: Arc<RedisCache>,
    ttl_manager: Arc<TtlManager>,
}

impl CacheService {
    #[must_use]
    pub fn new(
        db: Arc<PgPool>,
        config: CacheConfig,
        redis: mazbri_core::redis::RedisClient,
    ) -> Self {
        let cache = Arc::new(RedisCache::with_client(db.clone(), config.clone(), redis));
        let ttl_manager = Arc::new(TtlManager::new(cache.clone()));
        Self {
            db,
            config: Arc::new(config),
            cache,
            ttl_manager,
        }
    }
    #[must_use]
    pub fn cache(&self) -> &Arc<RedisCache> {
        &self.cache
    }
    #[must_use]
    pub fn config(&self) -> &Arc<CacheConfig> {
        &self.config
    }
    #[must_use]
    pub fn ttl_manager(&self) -> &Arc<TtlManager> {
        &self.ttl_manager
    }
    #[must_use]
    pub fn db(&self) -> &Arc<PgPool> {
        &self.db
    }
}
