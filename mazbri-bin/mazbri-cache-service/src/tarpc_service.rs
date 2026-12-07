use mazbri_cache::{Cache, RedisCache, TtlManager};
use mazbri_core::config_watch::{CACHE_L1_VERSION_KEY, bump_config_version_and_notify};
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::RpcError;
use mazbri_rpc::cache::{
    CacheService, CacheStats, ClearRequest, ClearResponse, DeleteRequest, DeleteResponse,
    ExistsRequest, ExistsResponse, GetMultiRequest, GetMultiResponse, GetRequest, GetResponse,
    GetStatsRequest, GetStatsResponse, HealthResponse, SetMultiRequest, SetMultiResponse,
    SetRequest, SetResponse,
};
use sqlx::PgPool;
use sqlx::types::chrono::Utc;
use std::sync::Arc;
use std::time::Duration;
use tarpc::context::Context;
#[derive(Clone)]
pub struct CacheTarpcService {
    cache: Arc<RedisCache>,
    ttl_manager: Arc<TtlManager>,
    platform_db: Option<Arc<PgPool>>,
}
impl CacheTarpcService {
    pub fn new(
        cache: Arc<RedisCache>,
        ttl_manager: Arc<TtlManager>,
        platform_db: Option<Arc<PgPool>>,
    ) -> Self {
        Self {
            cache,
            ttl_manager,
            platform_db,
        }
    }
}
impl CacheService for CacheTarpcService {
    async fn get(self, _context: Context, req: GetRequest) -> GetResponse {
        match self.cache.get(&req.tenant_id, &req.key).await {
            Ok(Some(entry)) => GetResponse {
                found: true,
                value: entry.value,
                ttl_remaining: i64::saturating_from(entry.ttl),
                error: None,
            },
            Ok(None) => GetResponse {
                found: false,
                value: Vec::new(),
                ttl_remaining: 0,
                error: None,
            },
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                GetResponse {
                    found: false,
                    value: Vec::new(),
                    ttl_remaining: 0,
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn set(self, _context: Context, req: SetRequest) -> SetResponse {
        let ttl = Duration::from_secs(u64::saturating_from(req.ttl_seconds.max(0)));
        let endpoint = if req.endpoint.is_empty() {
            None
        } else {
            Some(req.endpoint.as_str())
        };
        match self
            .cache
            .set_with_endpoint(&req.tenant_id, &req.key, req.value, ttl, endpoint)
            .await
        {
            Ok(()) => SetResponse {
                success: true,
                error: None,
            },
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                SetResponse {
                    success: false,
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn delete(self, _context: Context, req: DeleteRequest) -> DeleteResponse {
        let exists = match self.cache.exists(&req.tenant_id, &req.key).await {
            Ok(exists) => exists,
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                return DeleteResponse {
                    success: false,
                    was_found: false,
                    error: Some(rpc_err),
                };
            }
        };
        if !exists {
            return DeleteResponse {
                success: true,
                was_found: false,
                error: None,
            };
        }
        match self.cache.delete(&req.tenant_id, &req.key).await {
            Ok(()) => DeleteResponse {
                success: true,
                was_found: true,
                error: None,
            },
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                DeleteResponse {
                    success: false,
                    was_found: false,
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn clear(self, _context: Context, req: ClearRequest) -> ClearResponse {
        match self.cache.clear_tenant_with_count(&req.tenant_id).await {
            Ok(entries_cleared) => {
                if let Some(ref platform_db) = self.platform_db
                    && let Err(err) =
                        bump_config_version_and_notify(platform_db, CACHE_L1_VERSION_KEY).await
                {
                    tracing::warn!(
                        error = %err,
                        "Failed to bump cache_l1_version after cache clear"
                    );
                }
                ClearResponse {
                    success: true,
                    entries_cleared: i32::saturating_from(entries_cleared),
                    error: None,
                }
            }
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                ClearResponse {
                    success: false,
                    entries_cleared: 0,
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn exists(self, _context: Context, req: ExistsRequest) -> ExistsResponse {
        match self.cache.exists(&req.tenant_id, &req.key).await {
            Ok(exists) => ExistsResponse {
                exists,
                error: None,
            },
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                ExistsResponse {
                    exists: false,
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn get_multi(self, _context: Context, req: GetMultiRequest) -> GetMultiResponse {
        let keys: Vec<String> = req.keys.clone();
        match self.cache.get_multi(&req.tenant_id, &keys).await {
            Ok(results) => {
                let mut values = std::collections::HashMap::new();
                let mut missing_keys = Vec::new();
                for (key, result) in req.keys.into_iter().zip(results) {
                    match result {
                        Some(entry) => {
                            values.insert(key, entry.value);
                        }
                        None => {
                            missing_keys.push(key);
                        }
                    }
                }
                GetMultiResponse {
                    values,
                    missing_keys,
                    error: None,
                }
            }
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                GetMultiResponse {
                    values: std::collections::HashMap::new(),
                    missing_keys: Vec::new(),
                    error: Some(rpc_err),
                }
            }
        }
    }
    async fn set_multi(self, _context: Context, req: SetMultiRequest) -> SetMultiResponse {
        let entries: Vec<(String, Vec<u8>, Duration)> = req
            .entries
            .into_iter()
            .map(|(key, entry)| {
                let ttl = Duration::from_secs(u64::saturating_from(entry.ttl_seconds));
                (key, entry.value, ttl)
            })
            .collect();
        let count = i32::saturating_from(entries.len());
        match self.cache.set_multi(&req.tenant_id, entries).await {
            Ok(()) => SetMultiResponse {
                success: true,
                entries_set: count,
                error: None,
            },
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                SetMultiResponse {
                    success: false,
                    entries_set: 0,
                    error: Some(rpc_err),
                }
            }
        }
    }
    fn get_stats(
        self,
        _context: Context,
        req: GetStatsRequest,
    ) -> impl std::future::Future<Output = GetStatsResponse> {
        let stats = if req.tenant_id.is_empty() {
            self.ttl_manager.get_global_stats()
        } else {
            self.ttl_manager.get_stats(&req.tenant_id)
        };
        std::future::ready(match stats {
            Ok(cache_stats) => {
                let rpc_stats = CacheStats {
                    total_entries: i64::saturating_from(cache_stats.total_entries),
                    total_size_bytes: i64::saturating_from(cache_stats.total_size),
                    hit_count: i64::saturating_from(cache_stats.hit_count),
                    miss_count: i64::saturating_from(cache_stats.miss_count),
                    hit_rate: cache_stats.hit_rate(),
                    eviction_count: i64::saturating_from(cache_stats.expired_entries),
                };
                GetStatsResponse {
                    stats: Some(rpc_stats),
                    error: None,
                }
            }
            Err(e) => {
                let rpc_err = RpcError::from(&e);
                GetStatsResponse {
                    stats: None,
                    error: Some(rpc_err),
                }
            }
        })
    }
    fn health(self, _context: Context) -> impl std::future::Future<Output = HealthResponse> {
        std::future::ready(HealthResponse {
            status: "ok".to_string(),
            service: "cache-service".to_string(),
            timestamp: Utc::now().timestamp(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_cache::{CacheConfig, CacheEntry, CacheService as LibCacheService};

    fn test_tarpc_service() -> (CacheTarpcService, Arc<RedisCache>) {
        let redis =
            mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").expect("redis url");
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        let lib_svc = LibCacheService::new(Arc::new(db), CacheConfig::default(), redis);
        let cache = Arc::clone(lib_svc.cache());
        let ttl = Arc::clone(lib_svc.ttl_manager());
        (CacheTarpcService::new(Arc::clone(&cache), ttl, None), cache)
    }

    #[tokio::test]
    async fn get_stats_is_o1_without_redis_scan_and_rejects_wildcard_tenant() {
        let (svc, cache) = test_tarpc_service();
        cache
            .memory_cache()
            .insert(
                "tenant-stats",
                "k1",
                CacheEntry::new(vec![1u8; 64], 60, serde_json::json!({})),
            )
            .expect("insert L1");

        // Global stats succeed immediately without any Redis connection.
        let global = svc
            .clone()
            .get_stats(
                tarpc::context::current(),
                GetStatsRequest {
                    tenant_id: String::new(),
                },
            )
            .await;
        assert!(global.error.is_none());
        assert!(global.stats.is_some());

        // Per-tenant stats succeed in O(1) without Redis SCAN.
        let scoped = svc
            .clone()
            .get_stats(
                tarpc::context::current(),
                GetStatsRequest {
                    tenant_id: "tenant-stats".into(),
                },
            )
            .await;
        assert!(scoped.error.is_none());
        assert!(scoped.stats.is_some());

        // Wildcard tenant_id must fail validation.
        let bad = svc
            .clone()
            .get_stats(
                tarpc::context::current(),
                GetStatsRequest {
                    tenant_id: "tenant-*".into(),
                },
            )
            .await;
        assert!(bad.stats.is_none());
        assert!(bad.error.is_some());

        let health = svc.health(tarpc::context::current()).await;
        assert_eq!(health.status, "ok");
        assert_eq!(health.service, "cache-service");
    }
}
