use mazbri_cache::RedisCache;
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::RpcError;
use mazbri_rpc::cache::{
    CacheService, GetRequest, GetResponse, HealthResponse, SetRequest, SetResponse,
};
use sqlx::types::chrono::Utc;
use std::sync::Arc;
use std::time::Duration;
use tarpc::context::Context;

#[derive(Clone)]
pub struct CacheTarpcService {
    cache: Arc<RedisCache>,
}

impl CacheTarpcService {
    pub fn new(cache: Arc<RedisCache>) -> Self {
        Self { cache }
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
    use sqlx::PgPool;

    fn test_tarpc_service() -> (CacheTarpcService, Arc<RedisCache>) {
        let redis =
            mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").expect("redis url");
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        let lib_svc = LibCacheService::new(Arc::new(db), CacheConfig::default(), redis);
        let cache = Arc::clone(lib_svc.cache());
        (CacheTarpcService::new(Arc::clone(&cache)), cache)
    }

    #[tokio::test]
    async fn health_and_memory_cache_stats_work_without_redis() {
        let (svc, cache) = test_tarpc_service();
        cache
            .memory_cache()
            .insert(
                "tenant-stats",
                "k1",
                CacheEntry::new(vec![1u8; 64], 60, serde_json::json!({})),
            )
            .expect("insert L1");

        assert!(cache.stats(None).is_ok());
        assert!(cache.stats(Some("tenant-stats")).is_ok());
        assert!(cache.stats(Some("tenant-*")).is_err());

        let health = svc.health(tarpc::context::current()).await;
        assert_eq!(health.status, "ok");
        assert_eq!(health.service, "cache-service");
    }
}
