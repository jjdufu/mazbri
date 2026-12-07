use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::{RuntimeDecision, ValidationEnqueueRequest, ValidationResultRequest};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct CbProExtRepository {
    db: Option<Arc<PgPool>>,
    node_id: String,
}

#[derive(Debug, Clone)]
pub struct ValidationJobRecord {
    pub id: Uuid,
    pub cache_key: String,
    pub tenant_id: String,
    pub product_id: String,
    pub method: String,
    pub path: String,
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
        let node_id = hostname::get().map_or_else(
            |_| "unknown".to_string(),
            |value| value.to_string_lossy().to_string(),
        );
        Self { db, node_id }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn upsert_runtime_decision(&self, item: &RuntimeDecisionFlushItem) -> Result<()> {
        self.batch_upsert_runtime_decisions(std::slice::from_ref(item))
            .await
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
    pub async fn enqueue_validation_job(
        &self,
        request: &ValidationEnqueueRequest,
    ) -> Result<Option<Uuid>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(None);
        };
        let row = sqlx::query(
            r"
            INSERT INTO mazbri_cbpro.validation_jobs (
                cache_key, tenant_id, product_id, method, path, reason, priority
            )
            VALUES ($1,$2,$3,$4,$5,$6,$7)
            ON CONFLICT (cache_key) WHERE status IN ('pending', 'running')
            DO UPDATE SET
                reason = EXCLUDED.reason,
                priority = LEAST(mazbri_cbpro.validation_jobs.priority, EXCLUDED.priority),
                updated_at = NOW()
            RETURNING id
            ",
        )
        .bind(&request.cache_key)
        .bind(&request.tenant_id)
        .bind(&request.product_id)
        .bind(&request.method)
        .bind(&request.path)
        .bind(&request.reason)
        .bind(request.priority)
        .fetch_optional(&**db)
        .await?;
        if let Some(row) = row {
            let id: Uuid = row.try_get("id")?;
            Ok(Some(id))
        } else {
            let existing = sqlx::query(
                r"
                SELECT id
                FROM mazbri_cbpro.validation_jobs
                WHERE cache_key = $1 AND status IN ('pending', 'running')
                ORDER BY updated_at DESC
                LIMIT 1
                ",
            )
            .bind(&request.cache_key)
            .fetch_optional(&**db)
            .await?;
            Ok(existing.map(|row| row.get("id")))
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn claim_validation_jobs(
        &self,
        limit: i64,
        lock_ttl_secs: i64,
    ) -> Result<Vec<ValidationJobRecord>> {
        let Some(db) = self.db.as_ref() else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(
            r"
            WITH picked AS (
                SELECT id
                FROM mazbri_cbpro.validation_jobs
                WHERE (status = 'pending' AND (locked_until IS NULL OR locked_until < NOW()))
                   OR (status = 'running' AND locked_until < NOW())
                ORDER BY priority ASC, scheduled_at ASC
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            )
            UPDATE mazbri_cbpro.validation_jobs AS jobs
            SET status = 'running',
                attempts = attempts + 1,
                locked_by = $2,
                locked_until = NOW() + ($3 || ' seconds')::interval,
                started_at = COALESCE(started_at, NOW()),
                updated_at = NOW()
            FROM picked
            WHERE jobs.id = picked.id
            RETURNING jobs.id, jobs.cache_key, jobs.tenant_id, jobs.product_id,
                      jobs.method, jobs.path
            ",
        )
        .bind(limit)
        .bind(&self.node_id)
        .bind(lock_ttl_secs)
        .fetch_all(&**db)
        .await?;
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            jobs.push(ValidationJobRecord {
                id: row.get("id"),
                cache_key: row.get("cache_key"),
                tenant_id: row.get("tenant_id"),
                product_id: row.get("product_id"),
                method: row.get("method"),
                path: row.get("path"),
            });
        }
        Ok(jobs)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn mark_validation_result(
        &self,
        request: &ValidationResultRequest,
        status: &str,
    ) -> Result<()> {
        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        sqlx::query(
            r"
            UPDATE mazbri_cbpro.validation_jobs
            SET status = $2,
                finished_at = NOW(),
                last_error = $3,
                updated_at = NOW()
            WHERE id = $1
            ",
        )
        .bind(Uuid::parse_str(&request.job_id).unwrap_or_else(|_| Uuid::nil()))
        .bind(status)
        .bind(request.message.as_deref())
        .execute(&**db)
        .await?;
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::BATCH_UPSERT_RUNTIME_DECISIONS_SQL;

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
}
