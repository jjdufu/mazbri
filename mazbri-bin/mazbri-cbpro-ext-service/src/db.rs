use anyhow::Result;
use bincode::Options;
use chrono::{DateTime, TimeZone, Utc};
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::RedisClient;
use mazbri_rpc::{CachedSnapshotRecord, RuntimeDecision};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct CbProExtRepository {
    db: Option<Arc<PgPool>>,
}

#[derive(Debug, Clone)]
pub struct RestoredRuntimeDecision {
    pub decision: RuntimeDecision,
    pub hit_count: u64,
    pub hit_count_since_validate: u64,
    pub validate_every_hits: u64,
    pub max_validate_interval_secs: u64,
    pub last_hit_at_unix_ms: i64,
    pub last_validated_at_unix_ms: i64,
}

#[derive(Debug, Clone)]
pub struct RuntimeDecisionFlushItem {
    pub decision: RuntimeDecision,
    pub hit_count_delta: u64,
    pub hit_count_since_validate: u64,
    pub validate_every_hits: u64,
    pub max_validate_interval_secs: u64,
    pub last_hit_at_unix_ms: i64,
    pub last_validated_at_unix_ms: i64,
}

pub(crate) const BATCH_UPSERT_RUNTIME_DECISIONS_SQL: &str = r"
INSERT INTO mazbri_cbpro.runtime_decisions (
    cache_key, tenant_id, product_id, method, path, mode, policy_version,
    latency_baseline_ms, latency_p50_ms, latency_p75_ms, latency_p95_ms,
    jitter_min_ms, jitter_max_ms, max_simulated_delay_ms, current_ttl_secs,
    hot_level, hit_count, hit_count_since_validate, validate_every_hits,
    max_validate_interval_secs, last_hit_at, last_validated_at,
    last_validation_status, stale_risk_level, generated_at, valid_until
)
SELECT
    u.cache_key, u.tenant_id, u.product_id, u.method, u.path, u.mode, u.policy_version,
    u.latency_baseline_ms, u.latency_p50_ms, u.latency_p75_ms, u.latency_p95_ms,
    u.jitter_min_ms, u.jitter_max_ms, u.max_simulated_delay_ms, u.current_ttl_secs,
    u.hot_level, u.hit_count_delta, u.hit_count_since_validate, u.validate_every_hits,
    u.max_validate_interval_secs, u.last_hit_at, u.last_validated_at,
    u.last_validation_status, u.stale_risk_level, u.generated_at, u.valid_until
FROM UNNEST(
    $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::bigint[],
    $8::double precision[], $9::double precision[], $10::double precision[], $11::double precision[],
    $12::bigint[], $13::bigint[], $14::bigint[], $15::bigint[],
    $16::integer[], $17::bigint[], $18::bigint[], $19::bigint[],
    $20::bigint[], $21::timestamptz[], $22::timestamptz[],
    $23::text[], $24::integer[], $25::timestamptz[], $26::timestamptz[]
) AS u(
    cache_key, tenant_id, product_id, method, path, mode, policy_version,
    latency_baseline_ms, latency_p50_ms, latency_p75_ms, latency_p95_ms,
    jitter_min_ms, jitter_max_ms, max_simulated_delay_ms, current_ttl_secs,
    hot_level, hit_count_delta, hit_count_since_validate, validate_every_hits,
    max_validate_interval_secs, last_hit_at, last_validated_at,
    last_validation_status, stale_risk_level, generated_at, valid_until
)
ON CONFLICT (cache_key) DO UPDATE SET
    tenant_id = EXCLUDED.tenant_id,
    product_id = EXCLUDED.product_id,
    method = EXCLUDED.method,
    path = EXCLUDED.path,
    mode = EXCLUDED.mode,
    policy_version = EXCLUDED.policy_version,
    latency_baseline_ms = EXCLUDED.latency_baseline_ms,
    latency_p50_ms = EXCLUDED.latency_p50_ms,
    latency_p75_ms = EXCLUDED.latency_p75_ms,
    latency_p95_ms = EXCLUDED.latency_p95_ms,
    jitter_min_ms = EXCLUDED.jitter_min_ms,
    jitter_max_ms = EXCLUDED.jitter_max_ms,
    max_simulated_delay_ms = EXCLUDED.max_simulated_delay_ms,
    current_ttl_secs = EXCLUDED.current_ttl_secs,
    hot_level = EXCLUDED.hot_level,
    hit_count = mazbri_cbpro.runtime_decisions.hit_count + EXCLUDED.hit_count,
    hit_count_since_validate = EXCLUDED.hit_count_since_validate,
    validate_every_hits = EXCLUDED.validate_every_hits,
    max_validate_interval_secs = EXCLUDED.max_validate_interval_secs,
    last_hit_at = COALESCE(
        GREATEST(mazbri_cbpro.runtime_decisions.last_hit_at, EXCLUDED.last_hit_at),
        mazbri_cbpro.runtime_decisions.last_hit_at,
        EXCLUDED.last_hit_at
    ),
    last_validated_at = COALESCE(
        GREATEST(mazbri_cbpro.runtime_decisions.last_validated_at, EXCLUDED.last_validated_at),
        mazbri_cbpro.runtime_decisions.last_validated_at,
        EXCLUDED.last_validated_at
    ),
    last_validation_status = COALESCE(
        EXCLUDED.last_validation_status,
        mazbri_cbpro.runtime_decisions.last_validation_status
    ),
    stale_risk_level = EXCLUDED.stale_risk_level,
    generated_at = EXCLUDED.generated_at,
    valid_until = EXCLUDED.valid_until,
    updated_at = NOW()
";

fn opt_ts(unix_ms: i64) -> Option<DateTime<Utc>> {
    if unix_ms <= 0 {
        None
    } else {
        Utc.timestamp_millis_opt(unix_ms).single()
    }
}

impl CbProExtRepository {
    #[must_use]
    pub fn new(db: Option<Arc<PgPool>>) -> Self {
        Self { db }
    }

    /// Batch upsert runtime decisions via PostgreSQL `UNNEST`, atomically adding
    /// `hit_count_delta` to existing `hit_count` and preserving `last_hit_at` / `last_validated_at`.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn batch_upsert_runtime_decisions(
        &self,
        items: &[RuntimeDecisionFlushItem],
    ) -> Result<()> {
        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        if items.is_empty() {
            return Ok(());
        }

        let len = items.len();
        let mut cache_keys = Vec::with_capacity(len);
        let mut tenant_ids = Vec::with_capacity(len);
        let mut product_ids = Vec::with_capacity(len);
        let mut methods = Vec::with_capacity(len);
        let mut paths = Vec::with_capacity(len);
        let mut modes = Vec::with_capacity(len);
        let mut policy_versions = Vec::with_capacity(len);
        let mut latency_baselines = Vec::with_capacity(len);
        let mut latency_p50s = Vec::with_capacity(len);
        let mut latency_p75s = Vec::with_capacity(len);
        let mut latency_p95s = Vec::with_capacity(len);
        let mut jitter_mins = Vec::with_capacity(len);
        let mut jitter_maxs = Vec::with_capacity(len);
        let mut max_delays = Vec::with_capacity(len);
        let mut current_ttls = Vec::with_capacity(len);
        let mut hot_levels = Vec::with_capacity(len);
        let mut hit_count_deltas = Vec::with_capacity(len);
        let mut hit_counts_since_validate = Vec::with_capacity(len);
        let mut validate_every_hits = Vec::with_capacity(len);
        let mut max_validate_intervals = Vec::with_capacity(len);
        let mut last_hit_ats: Vec<Option<DateTime<Utc>>> = Vec::with_capacity(len);
        let mut last_validated_ats: Vec<Option<DateTime<Utc>>> = Vec::with_capacity(len);
        let mut last_validation_statuses: Vec<Option<String>> = Vec::with_capacity(len);
        let mut stale_risk_levels = Vec::with_capacity(len);
        let mut generated_ats: Vec<DateTime<Utc>> = Vec::with_capacity(len);
        let mut valid_untils: Vec<DateTime<Utc>> = Vec::with_capacity(len);

        let now = Utc::now();
        for item in items {
            let d = &item.decision;
            cache_keys.push(d.cache_key.clone());
            tenant_ids.push(d.tenant_id.clone());
            product_ids.push(d.product_id.clone());
            methods.push(d.method.clone());
            paths.push(d.path.clone());
            modes.push(d.mode.clone());
            policy_versions.push(i64::try_from(d.policy_version).unwrap_or(i64::MAX));
            latency_baselines.push(mazbri_core::num::u64_to_f64(d.latency_baseline_ms));
            latency_p50s.push(mazbri_core::num::u64_to_f64(d.latency_p50_ms));
            latency_p75s.push(mazbri_core::num::u64_to_f64(d.latency_p75_ms));
            latency_p95s.push(mazbri_core::num::u64_to_f64(d.latency_p95_ms));
            jitter_mins.push(i64::try_from(d.jitter_min_ms).unwrap_or(i64::MAX));
            jitter_maxs.push(i64::try_from(d.jitter_max_ms).unwrap_or(i64::MAX));
            max_delays.push(i64::try_from(d.max_simulated_delay_ms).unwrap_or(i64::MAX));
            current_ttls.push(i64::try_from(d.current_ttl_secs).unwrap_or(i64::MAX));
            hot_levels.push(i32::try_from(d.hot_level).unwrap_or(i32::MAX));
            hit_count_deltas.push(i64::try_from(item.hit_count_delta).unwrap_or(i64::MAX));
            hit_counts_since_validate
                .push(i64::try_from(item.hit_count_since_validate).unwrap_or(i64::MAX));
            validate_every_hits
                .push(i64::try_from(item.validate_every_hits.max(1)).unwrap_or(i64::MAX));
            max_validate_intervals
                .push(i64::try_from(item.max_validate_interval_secs.max(1)).unwrap_or(i64::MAX));
            last_hit_ats.push(opt_ts(item.last_hit_at_unix_ms));
            last_validated_ats.push(opt_ts(item.last_validated_at_unix_ms));
            last_validation_statuses.push(d.last_validation_status.clone());
            stale_risk_levels.push(0_i32);
            generated_ats.push(opt_ts(d.generated_at_unix_ms).unwrap_or(now));
            valid_untils.push(opt_ts(d.valid_until_unix_ms).unwrap_or(now));
        }

        sqlx::query(BATCH_UPSERT_RUNTIME_DECISIONS_SQL)
            .bind(cache_keys)
            .bind(tenant_ids)
            .bind(product_ids)
            .bind(methods)
            .bind(paths)
            .bind(modes)
            .bind(policy_versions)
            .bind(latency_baselines)
            .bind(latency_p50s)
            .bind(latency_p75s)
            .bind(latency_p95s)
            .bind(jitter_mins)
            .bind(jitter_maxs)
            .bind(max_delays)
            .bind(current_ttls)
            .bind(hot_levels)
            .bind(hit_count_deltas)
            .bind(hit_counts_since_validate)
            .bind(validate_every_hits)
            .bind(max_validate_intervals)
            .bind(last_hit_ats)
            .bind(last_validated_ats)
            .bind(last_validation_statuses)
            .bind(stale_risk_levels)
            .bind(generated_ats)
            .bind(valid_untils)
            .execute(&**db)
            .await?;
        Ok(())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_runtime_decision(
        &self,
        cache_key: &str,
    ) -> Result<Option<RestoredRuntimeDecision>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(None);
        };
        let row = sqlx::query(
            r"
            SELECT cache_key, tenant_id, product_id, method, path, mode, policy_version,
                   latency_baseline_ms, latency_p50_ms, latency_p75_ms, latency_p95_ms,
                   jitter_min_ms, jitter_max_ms, max_simulated_delay_ms, current_ttl_secs,
                   hot_level, hit_count, hit_count_since_validate, validate_every_hits,
                   max_validate_interval_secs, last_hit_at, last_validated_at,
                   last_validation_status, generated_at, valid_until
            FROM mazbri_cbpro.runtime_decisions
            WHERE cache_key = $1
            ",
        )
        .bind(cache_key)
        .fetch_optional(&**db)
        .await?;
        Ok(row.map(|row| Self::restored_runtime_decision_from_row(&row)))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn list_runtime_decisions(&self, limit: i64) -> Result<Vec<RestoredRuntimeDecision>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(
            r"
            SELECT cache_key, tenant_id, product_id, method, path, mode, policy_version,
                   latency_baseline_ms, latency_p50_ms, latency_p75_ms, latency_p95_ms,
                   jitter_min_ms, jitter_max_ms, max_simulated_delay_ms, current_ttl_secs,
                   hot_level, hit_count, hit_count_since_validate, validate_every_hits,
                   max_validate_interval_secs, last_hit_at, last_validated_at,
                   last_validation_status, generated_at, valid_until
            FROM mazbri_cbpro.runtime_decisions
            ORDER BY updated_at DESC
            LIMIT $1
            ",
        )
        .bind(limit)
        .fetch_all(&**db)
        .await?;
        Ok(rows
            .iter()
            .map(Self::restored_runtime_decision_from_row)
            .collect())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn restore_runtime_decisions(&self) -> Result<Vec<RestoredRuntimeDecision>> {
        self.list_runtime_decisions(10_000).await
    }

    #[must_use]
    pub fn is_missing_cbpro_schema_error(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<sqlx::Error>()
                .is_some_and(|sqlx_error| {
                    matches!(
                        sqlx_error,
                        sqlx::Error::Database(database_error)
                            if matches!(database_error.code().as_deref(), Some("42P01" | "3F000"))
                    )
                })
        })
    }

    fn restored_runtime_decision_from_row(row: &sqlx::postgres::PgRow) -> RestoredRuntimeDecision {
        let valid_until = row
            .try_get::<Option<DateTime<Utc>>, _>("valid_until")
            .ok()
            .flatten()
            .map_or_default(|dt| dt.timestamp_millis());
        let generated_at = row
            .try_get::<Option<DateTime<Utc>>, _>("generated_at")
            .ok()
            .flatten()
            .map_or_default(|dt| dt.timestamp_millis());
        let last_hit_at_unix_ms = row
            .try_get::<Option<DateTime<Utc>>, _>("last_hit_at")
            .ok()
            .flatten()
            .map_or_default(|dt| dt.timestamp_millis());
        let last_validated_dt = row
            .try_get::<Option<DateTime<Utc>>, _>("last_validated_at")
            .ok()
            .flatten();
        let last_validated_at_unix_ms =
            last_validated_dt.map_or_default(|dt| dt.timestamp_millis());
        let hit_count = u64::saturating_from(row.get::<i64, _>("hit_count").max(0));
        let hit_count_since_validate_i64 = row.get::<i64, _>("hit_count_since_validate");
        let validate_every_hits_i64 = row.get::<i64, _>("validate_every_hits");
        let max_validate_interval_secs_i64 = row.get::<i64, _>("max_validate_interval_secs");

        let decision = RuntimeDecision {
            cache_key: row.get("cache_key"),
            tenant_id: row.get("tenant_id"),
            product_id: row.get("product_id"),
            method: row.get("method"),
            path: row.get("path"),
            mode: row.get("mode"),
            policy_version: u64::saturating_from(row.get::<i64, _>("policy_version").max(0)),
            latency_baseline_ms: mazbri_core::num::f64_to_u64(
                row.get::<Option<f64>, _>("latency_baseline_ms")
                    .unwrap_or(120.0),
            ),
            latency_p50_ms: mazbri_core::num::f64_to_u64(
                row.get::<Option<f64>, _>("latency_p50_ms").unwrap_or(120.0),
            ),
            latency_p75_ms: mazbri_core::num::f64_to_u64(
                row.get::<Option<f64>, _>("latency_p75_ms").unwrap_or(132.0),
            ),
            latency_p95_ms: mazbri_core::num::f64_to_u64(
                row.get::<Option<f64>, _>("latency_p95_ms").unwrap_or(150.0),
            ),
            jitter_min_ms: u64::saturating_from(row.get::<i64, _>("jitter_min_ms").max(0)),
            jitter_max_ms: u64::saturating_from(row.get::<i64, _>("jitter_max_ms").max(0)),
            max_simulated_delay_ms: u64::saturating_from(
                row.get::<i64, _>("max_simulated_delay_ms").max(0),
            ),
            current_ttl_secs: u64::saturating_from(row.get::<i64, _>("current_ttl_secs").max(0)),
            validate_due: hit_count_since_validate_i64 >= validate_every_hits_i64
                || last_validated_dt.is_none_or(|ts| {
                    (Utc::now() - ts).num_seconds() >= max_validate_interval_secs_i64
                }),
            hot_level: u32::saturating_from(row.get::<i32, _>("hot_level").max(0)),
            last_validation_status: row
                .try_get::<Option<String>, _>("last_validation_status")
                .ok()
                .flatten(),
            valid_until_unix_ms: valid_until,
            generated_at_unix_ms: generated_at,
        };
        RestoredRuntimeDecision {
            decision,
            hit_count,
            hit_count_since_validate: u64::saturating_from(hit_count_since_validate_i64.max(0)),
            validate_every_hits: u64::saturating_from(validate_every_hits_i64.max(1)),
            max_validate_interval_secs: u64::saturating_from(max_validate_interval_secs_i64.max(1)),
            last_hit_at_unix_ms,
            last_validated_at_unix_ms,
        }
    }
}

/// Fencing check run inside the batch transaction: the lock for `key` is still granted to
/// the holder session `pid` (bigint advisory key = `classid:high32`, `objid:low32`, `objsubid 1`).
pub(crate) const LOCK_FENCE_SQL: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
     AND granted AND pid = $1 AND objsubid = 1 \
     AND classid::bigint = ($2 >> 32) AND objid::bigint = ($2 & 4294967295))";

pub(crate) const UPSERT_PAYLOAD_SNAPSHOT_SQL: &str = r"
INSERT INTO mazbri_cbpro.payload_snapshots (
    scope_key, product_id, biz_fingerprint,
    storage_tier, inline_body, snapshot_object_key,
    pdf_status, pdf_source_url, pdf_object_key,
    pdf_retry_count, pdf_next_retry_at,
    response_ct, response_sha256, request_id,
    upstream_at, expires_at, updated_at
)
VALUES (
    $1, $2, $3,
    $4, $5, $6,
    $7, $8, NULL,
    0, NULL,
    $9, $10, $11,
    $12, $13, NOW()
)
ON CONFLICT (scope_key, product_id, biz_fingerprint) DO UPDATE SET
    storage_tier = EXCLUDED.storage_tier,
    inline_body = EXCLUDED.inline_body,
    snapshot_object_key = EXCLUDED.snapshot_object_key,
    pdf_status = EXCLUDED.pdf_status,
    pdf_source_url = EXCLUDED.pdf_source_url,
    pdf_object_key = NULL,
    pdf_retry_count = 0,
    pdf_next_retry_at = NULL,
    response_ct = EXCLUDED.response_ct,
    response_sha256 = EXCLUDED.response_sha256,
    request_id = EXCLUDED.request_id,
    upstream_at = EXCLUDED.upstream_at,
    expires_at = CASE
        WHEN mazbri_cbpro.payload_snapshots.scope_key = '__shared__'
        THEN GREATEST(mazbri_cbpro.payload_snapshots.expires_at, EXCLUDED.expires_at)
        ELSE EXCLUDED.expires_at
    END,
    updated_at = NOW()
WHERE mazbri_cbpro.payload_snapshots.upstream_at <= EXCLUDED.upstream_at
RETURNING
    storage_tier, inline_body, snapshot_object_key, pdf_object_key,
    pdf_status, response_ct, response_sha256, upstream_at, expires_at
";

#[derive(Debug, Clone)]
pub struct SnapshotUpsertParams {
    pub scope_key: String,
    pub product_id: String,
    pub biz_fingerprint: String,
    pub storage_tier: String,
    pub inline_body: Option<Vec<u8>>,
    pub snapshot_object_key: Option<String>,
    pub pdf_status: String,
    pub pdf_source_url: Option<String>,
    pub response_ct: String,
    pub response_sha256: String,
    pub request_id: String,
    pub upstream_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

#[must_use]
pub fn cached_record_from_row(row: &sqlx::postgres::PgRow) -> CachedSnapshotRecord {
    CachedSnapshotRecord {
        storage_tier: row.get("storage_tier"),
        inline_body: row.get("inline_body"),
        snapshot_object_key: row.get("snapshot_object_key"),
        pdf_object_key: row.get("pdf_object_key"),
        pdf_status: row.get("pdf_status"),
        response_ct: row.get("response_ct"),
        response_sha256: row.get("response_sha256"),
        upstream_at_unix_ms: row
            .get::<DateTime<Utc>, _>("upstream_at")
            .timestamp_millis(),
        expires_at_unix_ms: row.get::<DateTime<Utc>, _>("expires_at").timestamp_millis(),
    }
}

/// Computes the `Redis` hot-cache TTL in seconds, capping at `hot_cache_max_ttl_secs`.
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

/// Writes `record` to `Redis` using `bincode::DefaultOptions::new()` and capped TTL.
///
/// # Errors
///
/// Returns an error if serialization or `Redis` write fails.
pub async fn write_snapshot_to_redis(
    redis: &RedisClient,
    scope_key: &str,
    product_id: &str,
    biz_fingerprint: &str,
    record: &CachedSnapshotRecord,
    fallback_grace_secs: u64,
    hot_cache_max_ttl_secs: u64,
) -> Result<()> {
    let now_unix_ms = Utc::now().timestamp_millis();
    let Some(ttl_secs) = compute_snapshot_redis_ttl_secs(
        record.expires_at_unix_ms,
        now_unix_ms,
        fallback_grace_secs,
        hot_cache_max_ttl_secs,
    ) else {
        return Ok(());
    };
    let key = redis.cbpro_snapshot_key(scope_key, product_id, biz_fingerprint);
    let payload = bincode::DefaultOptions::new().serialize(record)?;
    redis
        .set_ex_bytes(&key, &payload, ttl_secs)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

/// Executes an out-of-order protected snapshot `UPSERT` within an open `PostgreSQL` transaction.
///
/// # Errors
///
/// Returns an error if timestamp conversion or `PostgreSQL` query execution fails.
pub async fn upsert_payload_snapshot_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    params: &SnapshotUpsertParams,
) -> Result<Option<CachedSnapshotRecord>> {
    let upstream_at = Utc
        .timestamp_millis_opt(params.upstream_at_unix_ms)
        .single()
        .ok_or_else(|| {
            anyhow::anyhow!("invalid upstream_at_unix_ms {}", params.upstream_at_unix_ms)
        })?;
    let expires_at = Utc
        .timestamp_millis_opt(params.expires_at_unix_ms)
        .single()
        .ok_or_else(|| {
            anyhow::anyhow!("invalid expires_at_unix_ms {}", params.expires_at_unix_ms)
        })?;

    let row = sqlx::query(UPSERT_PAYLOAD_SNAPSHOT_SQL)
        .bind(&params.scope_key)
        .bind(&params.product_id)
        .bind(&params.biz_fingerprint)
        .bind(&params.storage_tier)
        .bind(params.inline_body.as_deref())
        .bind(params.snapshot_object_key.as_deref())
        .bind(&params.pdf_status)
        .bind(params.pdf_source_url.as_deref())
        .bind(&params.response_ct)
        .bind(&params.response_sha256)
        .bind(&params.request_id)
        .bind(upstream_at)
        .bind(expires_at)
        .fetch_optional(&mut **tx)
        .await?;

    Ok(row.as_ref().map(cached_record_from_row))
}

#[cfg(test)]
mod tests {
    use super::{BATCH_UPSERT_RUNTIME_DECISIONS_SQL, LOCK_FENCE_SQL, UPSERT_PAYLOAD_SNAPSHOT_SQL};

    #[test]
    fn batch_upsert_sql_accumulates_hit_count_and_preserves_timestamps() {
        assert!(BATCH_UPSERT_RUNTIME_DECISIONS_SQL.contains("FROM UNNEST("));
        assert!(
            BATCH_UPSERT_RUNTIME_DECISIONS_SQL.contains(
                "hit_count = mazbri_cbpro.runtime_decisions.hit_count + EXCLUDED.hit_count"
            )
        );
        assert!(
            BATCH_UPSERT_RUNTIME_DECISIONS_SQL
                .contains("GREATEST(mazbri_cbpro.runtime_decisions.last_hit_at")
        );
        assert!(
            BATCH_UPSERT_RUNTIME_DECISIONS_SQL
                .contains("GREATEST(mazbri_cbpro.runtime_decisions.last_validated_at")
        );
    }

    #[test]
    fn snapshot_upsert_sql_guards_upstream_at_and_shared_expires_at() {
        assert!(
            UPSERT_PAYLOAD_SNAPSHOT_SQL.contains(
                "WHERE mazbri_cbpro.payload_snapshots.upstream_at <= EXCLUDED.upstream_at"
            )
        );
        assert!(UPSERT_PAYLOAD_SNAPSHOT_SQL.contains("RETURNING"));
        assert!(
            UPSERT_PAYLOAD_SNAPSHOT_SQL
                .contains("WHEN mazbri_cbpro.payload_snapshots.scope_key = '__shared__'")
        );
        assert!(LOCK_FENCE_SQL.contains("objsubid = 1") && LOCK_FENCE_SQL.contains("($2 >> 32)"));
    }
}
