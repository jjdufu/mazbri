use super::product_detail_store::ProductDetailStore;
use super::tenant_cache_config::{TenantCacheConfigSnapshot, TenantCacheConfigStore};
use super::{Duration, PgPool, ProductConfig, ProductService};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};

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

impl ProductService {
    /// Build a product service.
    ///
    /// `cache_db` is the cache-service Postgres pool (`cache_configs`). When
    /// `None`, `get_tenant_cache_config` returns the disabled default snapshot.
    #[must_use]
    pub fn new(db: PgPool, config: ProductConfig, cache_db: Option<PgPool>) -> Self {
        let product_detail_store = ProductDetailStore::new(db.clone(), config);
        Self {
            db,
            product_detail_store,
            cache_config_store: TenantCacheConfigStore::new(cache_db),
        }
    }

    /// Resolve the tenant's `cache_configs` snapshot synchronously from memory (zero DB I/O).
    #[must_use]
    pub fn get_tenant_cache_config(&self, tenant_id: uuid::Uuid) -> TenantCacheConfigSnapshot {
        self.cache_config_store.get(tenant_id)
    }

    /// Reload all active `cache_configs` rows into the atomic in-memory snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the cache database query fails or exceeds the 2s hard timeout.
    pub async fn refresh_cache_config_snapshot(&self) -> anyhow::Result<usize> {
        self.cache_config_store.refresh_all().await
    }

    /// Schedule a coalesced background refresh of the active `cache_configs` snapshot,
    /// returning a notification handle that fires once the triggered round finishes.
    #[must_use]
    pub fn trigger_cache_config_refresh(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.cache_config_store.trigger_refresh()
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
