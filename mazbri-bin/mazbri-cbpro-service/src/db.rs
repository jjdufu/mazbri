use anyhow::Result;
use bincode::Options;
use chrono::{DateTime, Utc};
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::RedisClient;
use mazbri_rpc::CachedSnapshotRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisFallbackEntry {
    data: JsonValue,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct DbCacheEntry {
    pub data: JsonValue,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl DbCacheEntry {
    pub fn is_expired(&self) -> bool {
        chrono::Utc::now() > self.expires_at
    }

    pub fn age_secs(&self) -> i64 {
        (chrono::Utc::now() - self.created_at).num_seconds().max(0)
    }

    pub fn to_local_entry(&self, local_ttl: Duration) -> LocalCacheEntry {
        LocalCacheEntry {
            data: self.data.clone(),
            created_at: Instant::now(),
            local_cached_at: Instant::now(),
            local_ttl,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalCacheEntry {
    pub data: JsonValue,
    pub created_at: Instant,
    pub local_cached_at: Instant,
    pub local_ttl: Duration,
}

impl LocalCacheEntry {
    pub fn is_local_expired(&self) -> bool {
        self.local_cached_at.elapsed() > self.local_ttl
    }
}

#[derive(Debug, Clone)]
pub struct SetCacheParams<'a> {
    pub cache_key: &'a str,
    pub data: &'a JsonValue,
    pub ttl_secs: i64,
    pub last_refreshed_at: Option<DateTime<Utc>>,
}

pub struct RedisFallbackRepository {
    redis: RedisClient,
    node_id: String,
}

impl RedisFallbackRepository {
    #[must_use]
    pub fn new(redis: RedisClient) -> Self {
        let node_id = hostname::get().map_or_else(
            |_| "unknown".to_string(),
            |h| h.to_string_lossy().to_string(),
        );
        Self { redis, node_id }
    }

    #[must_use]
    pub fn redis_client(&self) -> &RedisClient {
        &self.redis
    }

    pub async fn get(&self, cache_key: &str) -> Result<Option<DbCacheEntry>> {
        let redis_key = self.redis.fallback_key(cache_key);
        let row = self
            .redis
            .get_bytes(&redis_key)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(match row {
            Some(bytes) => {
                let entry: RedisFallbackEntry = serde_json::from_slice(&bytes)?;
                if chrono::Utc::now() > entry.expires_at {
                    None
                } else {
                    Some(DbCacheEntry {
                        data: entry.data,
                        created_at: entry.created_at,
                        expires_at: entry.expires_at,
                    })
                }
            }
            None => None,
        })
    }

    pub async fn set(&self, params: SetCacheParams<'_>) -> Result<()> {
        let ttl_secs = usize::saturating_from(params.ttl_secs.max(1));
        let expires_at = Utc::now() + chrono::Duration::seconds(params.ttl_secs.max(1));
        let entry = RedisFallbackEntry {
            data: params.data.clone(),
            created_at: params.last_refreshed_at.unwrap_or_else(Utc::now),
            expires_at,
        };
        let payload = serde_json::to_vec(&entry)?;
        let redis_key = self.redis.fallback_key(params.cache_key);
        self.redis
            .set_ex_bytes(&redis_key, &payload, ttl_secs)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        debug!(
            cache_key = % params.cache_key, ttl_secs = params.ttl_secs, node_id = % self
            .node_id, "Cache entry stored in Redis"
        );
        Ok(())
    }
}

/// Computes the Redis hot-cache TTL in seconds, capping at `hot_cache_max_ttl_secs`.
///
/// Returns `None` if `now_unix_ms` is already past `expires_at_unix_ms + fallback_grace_secs * 1000`.
#[must_use]
pub fn compute_snapshot_redis_ttl_secs(
    expires_at_unix_ms: i64,
    now_unix_ms: i64,
    fallback_grace_secs: u64,
    hot_cache_max_ttl_secs: u64,
) -> Option<usize> {
    let cap = hot_cache_max_ttl_secs.max(1);
    let grace_ms = i64::try_from(fallback_grace_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    let grace_deadline_ms = expires_at_unix_ms.saturating_add(grace_ms);
    if now_unix_ms > grace_deadline_ms {
        return None;
    }
    let ttl_secs_u64 = if now_unix_ms <= expires_at_unix_ms {
        let remaining_secs = ((expires_at_unix_ms - now_unix_ms) / 1_000).max(1);
        u64::saturating_from(remaining_secs)
            .saturating_add(fallback_grace_secs)
            .min(cap)
    } else {
        let grace_remaining_secs = ((grace_deadline_ms - now_unix_ms) / 1_000).max(1);
        u64::saturating_from(grace_remaining_secs).min(cap)
    };
    Some(usize::saturating_from(ttl_secs_u64.max(1)))
}

#[derive(Clone)]
pub struct SnapshotRedisCache {
    redis: Option<RedisClient>,
}

impl SnapshotRedisCache {
    #[must_use]
    pub fn new(redis: Option<RedisClient>) -> Self {
        Self { redis }
    }

    /// Reads and bincode-decodes a hot snapshot record from `Redis`.
    ///
    /// # Errors
    ///
    /// Returns an error if `Redis` communication or `bincode` deserialization fails.
    pub async fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> Result<Option<CachedSnapshotRecord>> {
        let Some(ref redis) = self.redis else {
            return Ok(None);
        };
        let key = redis.cbpro_snapshot_key(scope_key, product_id, biz_fingerprint);
        let Some(bytes) = redis
            .get_bytes(&key)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?
        else {
            return Ok(None);
        };
        let record: CachedSnapshotRecord = bincode::DefaultOptions::new().deserialize(&bytes)?;
        Ok(Some(record))
    }

    /// Bincode-encodes and writes a snapshot record to `Redis` with bounded TTL.
    ///
    /// # Errors
    ///
    /// Returns an error if `bincode` serialization or `Redis` write fails.
    pub async fn set_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
        record: &CachedSnapshotRecord,
        ttl_secs: usize,
    ) -> Result<()> {
        let Some(ref redis) = self.redis else {
            return Ok(());
        };
        let key = redis.cbpro_snapshot_key(scope_key, product_id, biz_fingerprint);
        let bytes = bincode::DefaultOptions::new().serialize(record)?;
        redis
            .set_ex_bytes(&key, &bytes, ttl_secs.max(1))
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct SnapshotColdPgRepository {
    pool: Option<Arc<PgPool>>,
}

impl SnapshotColdPgRepository {
    #[must_use]
    pub fn new(pool: Option<Arc<PgPool>>) -> Self {
        Self { pool }
    }

    /// Queries `mazbri_cbpro.payload_snapshots` by composite primary key.
    ///
    /// # Errors
    ///
    /// Returns an error if the `PostgreSQL` query fails.
    pub async fn get_snapshot(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> Result<Option<CachedSnapshotRecord>> {
        let Some(ref pool) = self.pool else {
            return Ok(None);
        };
        let row = sqlx::query(
            r"
            SELECT storage_tier, inline_body, snapshot_object_key, pdf_object_key,
                   pdf_status, response_ct, response_sha256, upstream_at, expires_at
            FROM mazbri_cbpro.payload_snapshots
            WHERE scope_key = $1 AND product_id = $2 AND biz_fingerprint = $3
            ",
        )
        .bind(scope_key)
        .bind(product_id)
        .bind(biz_fingerprint)
        .fetch_optional(&**pool)
        .await?;

        Ok(row.map(|r| CachedSnapshotRecord {
            storage_tier: r.get("storage_tier"),
            inline_body: r.get("inline_body"),
            snapshot_object_key: r.get("snapshot_object_key"),
            pdf_object_key: r.get("pdf_object_key"),
            pdf_status: r.get("pdf_status"),
            response_ct: r.get("response_ct"),
            response_sha256: r.get("response_sha256"),
            upstream_at_unix_ms: r.get::<DateTime<Utc>, _>("upstream_at").timestamp_millis(),
            expires_at_unix_ms: r.get::<DateTime<Utc>, _>("expires_at").timestamp_millis(),
        }))
    }
}
