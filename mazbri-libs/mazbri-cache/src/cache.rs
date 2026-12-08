use super::metrics::{
    CACHE_ENTRIES, CACHE_MEMORY_BYTES, EvictionRecorder, add_tenant_size_estimate,
    clear_all_tenant_size_estimates, sub_tenant_size_estimate,
};
use chrono::{DateTime, Utc};
use mazbri_core::num::SaturatingFrom;
use moka::notification::RemovalCause;
use moka::policy::Expiry;
use moka::sync::Cache as MokaCache;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub value: Vec<u8>,
    pub ttl: u64,
    pub expires_at: DateTime<Utc>,
    pub metadata: serde_json::Value,
}

impl CacheEntry {
    #[must_use]
    pub fn new(value: Vec<u8>, ttl: u64, metadata: serde_json::Value) -> Self {
        let expires_at = Utc::now() + chrono::Duration::seconds(i64::saturating_from(ttl));
        Self {
            value,
            ttl,
            expires_at,
            metadata,
        }
    }

    #[must_use]
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

struct CacheEntryExpiry;

impl Expiry<String, Arc<CacheEntry>> for CacheEntryExpiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &Arc<CacheEntry>,
        _created_at: Instant,
    ) -> Option<Duration> {
        let remaining = (value.expires_at - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        Some(remaining)
    }

    fn expire_after_update(
        &self,
        _key: &String,
        value: &Arc<CacheEntry>,
        _updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        let remaining = (value.expires_at - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        Some(remaining)
    }
}

#[derive(Clone)]
pub struct MemoryCache {
    data: MokaCache<String, Arc<CacheEntry>>,
    max_entry_size: u64,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
    evictions: Arc<AtomicU64>,
}

impl MemoryCache {
    #[must_use]
    pub fn new(max_capacity_bytes: u64, max_entry_size: u64) -> Self {
        let capacity = if max_capacity_bytes == 0 {
            tracing::warn!(
                max_capacity_bytes,
                "max_capacity_bytes must be > 0, falling back to default 64 MiB"
            );
            64 * 1024 * 1024
        } else {
            max_capacity_bytes
        };
        let evictions = Arc::new(AtomicU64::new(0));
        let evictions_for_listener = Arc::clone(&evictions);
        let data = MokaCache::builder()
            .max_capacity(capacity)
            .expire_after(CacheEntryExpiry)
            .weigher(|_key: &String, entry: &Arc<CacheEntry>| {
                u32::try_from(entry.value.len()).unwrap_or(u32::MAX).max(1)
            })
            .support_invalidation_closures()
            .eviction_listener(move |key, value: Arc<CacheEntry>, cause| {
                let bytes = i64::saturating_from(value.value.len());
                if let Some((tenant_id, _)) = key.split_once(':') {
                    sub_tenant_size_estimate(tenant_id, bytes);
                }
                match cause {
                    RemovalCause::Size => {
                        evictions_for_listener.fetch_add(1, Ordering::Relaxed);
                        EvictionRecorder::new("size").record();
                    }
                    RemovalCause::Expired => {
                        evictions_for_listener.fetch_add(1, Ordering::Relaxed);
                        EvictionRecorder::new("expired").record();
                    }
                    RemovalCause::Explicit | RemovalCause::Replaced => {}
                }
            })
            .build();
        Self {
            data,
            max_entry_size,
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
            evictions,
        }
    }

    fn publish_gauges(&self) {
        CACHE_ENTRIES.set(i64::saturating_from(self.data.entry_count()));
        CACHE_MEMORY_BYTES.set(i64::saturating_from(self.data.weighted_size()));
    }

    fn make_key(tenant_id: &str, key: &str) -> String {
        format!("{tenant_id}:{key}")
    }

    /// # Errors
    ///
    /// 单条缓存值超过 `max_entry_size` 限制时返回校验错误。
    pub fn insert(
        &self,
        tenant_id: &str,
        key: &str,
        entry: CacheEntry,
    ) -> Result<(), mazbri_core::CoreError> {
        if entry.value.len() as u64 > self.max_entry_size {
            return Err(mazbri_core::CoreError::Validation(format!(
                "缓存值大小超过限制 ({} bytes, max: {} bytes)",
                entry.value.len(),
                self.max_entry_size
            )));
        }
        let entry_len = i64::saturating_from(entry.value.len());
        let cache_key = Self::make_key(tenant_id, key);
        self.data.insert(cache_key, Arc::new(entry));
        add_tenant_size_estimate(tenant_id, entry_len);
        self.data.run_pending_tasks();
        self.publish_gauges();
        Ok(())
    }

    #[must_use]
    pub fn get(&self, tenant_id: &str, key: &str) -> Option<Arc<CacheEntry>> {
        let cache_key = Self::make_key(tenant_id, key);
        let found = self.data.get(&cache_key);
        if found.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    #[must_use]
    pub fn remove(&self, tenant_id: &str, key: &str) -> Option<Arc<CacheEntry>> {
        let cache_key = Self::make_key(tenant_id, key);
        let removed = self.data.remove(&cache_key);
        self.publish_gauges();
        removed
    }

    pub fn clear_tenant(&self, tenant_id: &str) {
        let prefix = format!("{tenant_id}:");
        let _ = self
            .data
            .invalidate_entries_if(move |k, _| k.starts_with(&prefix));
        self.data.run_pending_tasks();
        self.publish_gauges();
    }

    pub fn clear_all(&self) {
        self.data.invalidate_all();
        self.data.run_pending_tasks();
        clear_all_tenant_size_estimates();
        CACHE_ENTRIES.set(0);
        CACHE_MEMORY_BYTES.set(0);
    }

    #[must_use]
    pub fn entry_count(&self) -> u64 {
        self.data.entry_count()
    }

    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.data.weighted_size()
    }

    #[must_use]
    pub fn hit_count(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn miss_count(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn eviction_count(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.data.run_pending_tasks();
        usize::try_from(self.data.entry_count()).unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
