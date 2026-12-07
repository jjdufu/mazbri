use super::tenant_cache_enabled::TenantCacheEnabledLookup;
use super::{Cache, Duration, PgPool, ProductConfig, ProductService, TenantProductDetail};
use moka::Expiry;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::time::Instant;

/// Per-entry ±15% TTL jitter so bulk-warmed entries do not expire on the exact same millisecond.
pub(super) struct JitteredTtlExpiry {
    base_ttl: Duration,
    hasher: RandomState,
}

impl JitteredTtlExpiry {
    pub(super) fn new(base_ttl: Duration) -> Self {
        Self {
            base_ttl,
            hasher: RandomState::new(),
        }
    }

    pub(super) fn compute_ttl<K: Hash + ?Sized>(&self, key: &K) -> Duration {
        let base_ms = u64::try_from(self.base_ttl.as_millis()).unwrap_or(u64::MAX);
        if base_ms <= 1_000 {
            return self.base_ttl.max(Duration::from_millis(1));
        }
        // Scale to [85%, 115%] in integer milliseconds (301 discrete buckets).
        let jitter_span_ms = (base_ms * 3) / 10; // 30% total span -> ±15%
        let offset_ms = if jitter_span_ms == 0 {
            0
        } else {
            self.hasher.hash_one(key) % (jitter_span_ms + 1)
        };
        let min_ms = base_ms.saturating_sub(jitter_span_ms / 2);
        Duration::from_millis(min_ms.saturating_add(offset_ms).max(1_000))
    }
}

impl Expiry<String, Option<TenantProductDetail>> for JitteredTtlExpiry {
    fn expire_after_create(
        &self,
        key: &String,
        _value: &Option<TenantProductDetail>,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(self.compute_ttl(key))
    }

    fn expire_after_update(
        &self,
        key: &String,
        _value: &Option<TenantProductDetail>,
        _updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(self.compute_ttl(key))
    }
}

impl ProductService {
    /// Build a product service.
    ///
    /// `cache_db` is the cache-service Postgres pool (`cache_configs`). When
    /// `None`, snapshot `response_cache.enabled` stays false (skip cache RPC).
    #[must_use]
    pub fn new(db: PgPool, config: ProductConfig, cache_db: Option<PgPool>) -> Self {
        let base_ttl = Duration::from_secs(config.cache_ttl_secs.max(1));
        Self {
            db,
            tenant_product_detail_cache: Cache::builder()
                .max_capacity(config.cache_size.max(1) as u64)
                .expire_after(JitteredTtlExpiry::new(base_ttl))
                .build(),
            cache_enabled_lookup: TenantCacheEnabledLookup::new(cache_db),
        }
    }

    /// Drop a tenant's remembered `cache_configs.enabled` so the next snapshot
    /// reload hits Postgres (mgmt write path).
    pub async fn invalidate_cache_enabled(&self, tenant_id: uuid::Uuid) {
        self.cache_enabled_lookup.invalidate(tenant_id).await;
    }

    /// Drop all remembered `cache_configs.enabled` entries without clearing product details.
    pub fn invalidate_all_cache_enabled(&self) {
        self.cache_enabled_lookup.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn default_product_config_handles_multi_tenant_catalog() {
        let cfg = ProductConfig::default();
        assert_eq!(cfg.cache_size, 50_000);
        assert_eq!(cfg.cache_ttl_secs, 300);
    }

    #[test]
    fn jittered_ttl_expiry_spreads_keys_within_fifteen_percent() {
        let expiry = JitteredTtlExpiry::new(Duration::from_secs(300));
        let mut distinct = HashSet::new();
        for idx in 0..64_u32 {
            let key = format!("tenant-{idx}:prod-1");
            let ttl = expiry.compute_ttl(&key);
            assert!(
                ttl >= Duration::from_secs(255) && ttl <= Duration::from_secs(345),
                "ttl {ttl:?} out of ±15% range [255s, 345s]"
            );
            distinct.insert(ttl);
        }
        assert!(
            distinct.len() > 16,
            "expected TTL jitter across keys, got only {} distinct values",
            distinct.len()
        );
    }
}
