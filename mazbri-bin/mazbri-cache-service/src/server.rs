use crate::tarpc_service::CacheTarpcService;
use anyhow::Result;
use mazbri_cache::{CacheConfig, RedisCache};
use mazbri_core::config_watch::{CACHE_L1_VERSION_KEY, ConfigWatchConfig, spawn_config_watch};
use mazbri_rpc::cache::CacheService as CacheRpcService;
use mazbri_tls::TlsAcceptor;
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;

pub(crate) fn apply_pubsub_invalidation(cache: &mazbri_cache::RedisCache, payload: &str) {
    let target = payload.trim();
    if target.is_empty() || target == "*" {
        cache.clear_all_memory();
    } else if target == mazbri_cache::SHARED_MEMORY_NAMESPACE {
        cache
            .memory_cache()
            .clear_tenant(mazbri_cache::SHARED_MEMORY_NAMESPACE);
    } else if let Some(rest) = target.strip_prefix(mazbri_cache::KEY_INVALIDATION_PREFIX) {
        if let Some((ns, key)) = rest.split_once(':') {
            let _ = cache.memory_cache().remove(ns, key);
        }
    } else {
        cache.invalidate_config_cache(target);
        cache.memory_cache().clear_tenant(target);
    }
}

pub struct CacheServeOptions {
    pub addr: SocketAddr,
    pub db: Arc<PgPool>,
    pub platform_watch: Option<(Arc<PgPool>, mazbri_core::DatabaseConfig, ConfigWatchConfig)>,
    pub cache_config: CacheConfig,
    pub redis: mazbri_core::redis::RedisClient,
    pub tls_acceptor: TlsAcceptor,
    pub max_connections: u32,
    pub shutdown_token: mazbri_service::CancellationToken,
}

pub async fn serve(opts: CacheServeOptions) -> Result<()> {
    let CacheServeOptions {
        addr,
        db,
        platform_watch,
        cache_config,
        redis,
        tls_acceptor,
        max_connections,
        shutdown_token,
    } = opts;
    info!(
        "Starting tarpc cache server on {} (max connections: {})",
        addr, max_connections
    );
    let cache = Arc::new(RedisCache::with_client(
        db,
        cache_config.clone(),
        redis.clone(),
    ));

    {
        let cache_for_maint = Arc::clone(&cache);
        let maint_shutdown = shutdown_token.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = maint_shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        cache_for_maint
                            .memory_cache()
                            .run_maintenance_and_publish_gauges();
                    }
                }
            }
        });
    }

    // Cross-replica L1 eviction via Redis Pub/Sub (always active even without platform_database).
    {
        let cache_for_pubsub = Arc::clone(&cache);
        let channel = redis.cache_l1_invalidation_channel();
        let _ = redis.spawn_pubsub_listener(channel, "cache_service_l1_inv", move |payload| {
            apply_pubsub_invalidation(&cache_for_pubsub, &payload);
        });
    }

    if let Some((platform_pool, listen_db, watch_cfg)) = platform_watch {
        let cache_for_watch = Arc::clone(&cache);
        spawn_config_watch(
            (*platform_pool).clone(),
            listen_db,
            watch_cfg,
            CACHE_L1_VERSION_KEY,
            "cache_service_l1_version",
            move || {
                let cache_inner = Arc::clone(&cache_for_watch);
                async move {
                    cache_inner.clear_all_memory();
                }
            },
        );
    }

    let service = CacheTarpcService::new(cache);
    mazbri_service::run_tarpc_server!(
        addr,
        service,
        tls_acceptor,
        max_connections,
        shutdown_token,
        |svc: CacheTarpcService, ch| {
            mazbri_core::tarpc_middleware::trace::execute_traced(ch, svc.serve())
        }
    )
    .await
    .map_err(|e| anyhow::anyhow!("tarpc server error: {e}"))?;
    info!("缓存服务关闭完成");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_cache::{CacheEntry, KEY_INVALIDATION_PREFIX, RedisCache, SHARED_MEMORY_NAMESPACE};

    fn test_redis_cache() -> RedisCache {
        let redis =
            mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").expect("redis url");
        let db =
            PgPool::connect_lazy("postgres://unused:unused@127.0.0.1:1/unused").expect("lazy pool");
        RedisCache::with_client(Arc::new(db), CacheConfig::default(), redis)
    }

    #[tokio::test]
    async fn pubsub_invalidation_isolates_shared_namespace_and_supports_single_key_and_wildcard() {
        let cache = test_redis_cache();
        let mem = cache.memory_cache();
        let entry = || CacheEntry::new(b"val".to_vec(), 60, serde_json::json!({}));

        mem.insert("tenant-a", "k1", entry()).expect("insert a1");
        mem.insert("tenant-a", "k2", entry()).expect("insert a2");
        mem.insert("tenant-b", "k1", entry()).expect("insert b1");
        mem.insert(SHARED_MEMORY_NAMESPACE, "shared-1", entry())
            .expect("insert shared");

        // Single-key invalidation removes only tenant-a:k1.
        apply_pubsub_invalidation(&cache, &format!("{KEY_INVALIDATION_PREFIX}tenant-a:k1"));
        assert!(mem.get("tenant-a", "k1").is_none());
        assert!(mem.get("tenant-a", "k2").is_some());
        assert!(mem.get(SHARED_MEMORY_NAMESPACE, "shared-1").is_some());

        // Per-tenant invalidation clears tenant-a without touching tenant-b or __shared__.
        apply_pubsub_invalidation(&cache, "tenant-a");
        assert!(mem.get("tenant-a", "k2").is_none());
        assert!(mem.get("tenant-b", "k1").is_some());
        assert!(mem.get(SHARED_MEMORY_NAMESPACE, "shared-1").is_some());

        // Shared namespace invalidation clears __shared__ without touching tenant-b.
        apply_pubsub_invalidation(&cache, SHARED_MEMORY_NAMESPACE);
        assert!(mem.get(SHARED_MEMORY_NAMESPACE, "shared-1").is_none());
        assert!(mem.get("tenant-b", "k1").is_some());

        // Wildcard clears everything remaining.
        apply_pubsub_invalidation(&cache, "*");
        assert!(mem.get("tenant-b", "k1").is_none());
    }
}
