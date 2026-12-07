use crate::cbpro_client::CBProClient;
use crate::config::CBProExtServiceConfig;
use crate::db::{CbProExtRepository, RestoredRuntimeDecision, RuntimeDecisionFlushItem};
use crate::greptime::GreptimeClient;
use crate::observations::now_unix_ms;
use crate::runtime::{
    RuntimeDecisionState, bounded_validation_cache_key, build_runtime_decision_cache_key,
    canonical_runtime_decision_key,
};
use crate::validation::{build_validation_request, process_validation_job};
use anyhow::Result;
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::{
    ObservationRequest, ObservationResponse, RuntimeDecisionRequest, RuntimeDecisionResponse,
    ValidationEnqueueRequest, ValidationEnqueueResponse, ValidationResultRequest,
    ValidationResultResponse,
};
use moka::sync::Cache;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

const RUNTIME_STATE_IDLE_SECS: u64 = 600;
const BATCH_UPSERT_CHUNK_SIZE: usize = 500;

pub struct CbProExtManager {
    config: CBProExtServiceConfig,
    repo: Arc<CbProExtRepository>,
    cbpro_client: Option<Arc<CBProClient>>,
    greptime_client: Option<GreptimeClient>,
    runtime_state: Cache<String, Arc<Mutex<RuntimeDecisionState>>>,
    dirty_keys: Mutex<HashSet<String>>,
}

fn state_from_restored(restored: RestoredRuntimeDecision) -> RuntimeDecisionState {
    let baseline_ema_ms = mazbri_core::num::u64_to_f64(restored.decision.latency_baseline_ms);
    RuntimeDecisionState {
        decision: restored.decision,
        hit_count: restored.hit_count,
        pending_hit_delta: 0,
        hit_count_since_validate: restored.hit_count_since_validate,
        validate_every_hits: restored.validate_every_hits,
        max_validate_interval_secs: restored.max_validate_interval_secs,
        baseline_ema_ms,
        last_hit_at_unix_ms: restored.last_hit_at_unix_ms,
        last_validated_at_unix_ms: restored.last_validated_at_unix_ms,
    }
}

fn snapshot_flush_item(
    state: &mut RuntimeDecisionState,
    take_delta: bool,
) -> RuntimeDecisionFlushItem {
    let hit_count_delta = if take_delta {
        std::mem::take(&mut state.pending_hit_delta)
    } else {
        0
    };
    RuntimeDecisionFlushItem {
        decision: state.decision.clone(),
        hit_count_delta,
        hit_count_since_validate: state.hit_count_since_validate,
        validate_every_hits: state.validate_every_hits,
        max_validate_interval_secs: state.max_validate_interval_secs,
        last_hit_at_unix_ms: state.last_hit_at_unix_ms,
        last_validated_at_unix_ms: state.last_validated_at_unix_ms,
    }
}

impl CbProExtManager {
    #[must_use]
    pub fn new(
        config: CBProExtServiceConfig,
        repo: Arc<CbProExtRepository>,
        cbpro_client: Option<Arc<CBProClient>>,
        greptime_client: Option<GreptimeClient>,
    ) -> Self {
        let max_cap = u64::try_from(config.runtime.max_runtime_entries.max(1)).unwrap_or(100_000);
        let runtime_state = Cache::builder()
            .max_capacity(max_cap)
            .time_to_idle(Duration::from_secs(RUNTIME_STATE_IDLE_SECS))
            .build();
        Self {
            config,
            repo,
            cbpro_client,
            greptime_client,
            runtime_state,
            dirty_keys: Mutex::new(HashSet::new()),
        }
    }

    fn mark_dirty(&self, key: &str) {
        self.dirty_keys.lock().insert(key.to_string());
    }

    fn apply_validation_outcome(&self, result: &ValidationResultRequest) {
        let key = canonical_runtime_decision_key(
            &result.tenant_id,
            &result.product_id,
            &result.method,
            &result.path,
            &result.cache_key,
        );
        let status_label = result.message.clone().or_else(|| {
            Some(if result.success {
                "completed".to_string()
            } else {
                "failed".to_string()
            })
        });
        if let Some(cell) = self.runtime_state.get(&key) {
            let mut state = cell.lock();
            state.mark_validated(status_label, now_unix_ms());
            drop(state);
            self.mark_dirty(&key);
        }
    }

    pub async fn record_observation(&self, request: ObservationRequest) -> ObservationResponse {
        let Some(raw_cache_key) = request.cache_key.clone() else {
            return ObservationResponse {
                success: true,
                error: None,
            };
        };
        let runtime_key = canonical_runtime_decision_key(
            &request.tenant_id,
            &request.product_id,
            &request.method,
            &request.path,
            &raw_cache_key,
        );
        let cell = self.runtime_state.get_with_by_ref(&runtime_key, || {
            Arc::new(Mutex::new(RuntimeDecisionState::new(
                &RuntimeDecisionRequest {
                    tenant_id: request.tenant_id.clone(),
                    product_id: request.product_id.clone(),
                    method: request.method.clone(),
                    path: request.path.clone(),
                    cache_key: raw_cache_key.clone(),
                    policy_version: None,
                },
                &self.config.runtime,
                now_unix_ms(),
            )))
        });
        let validate_due = {
            let mut state = cell.lock();
            state.observe(
                &request.event_type,
                request.service_total_ms,
                &self.config.runtime,
                now_unix_ms(),
            )
        };
        self.mark_dirty(&runtime_key);
        if validate_due && self.config.validation.enabled {
            let enqueue_request = build_validation_request(
                bounded_validation_cache_key(&raw_cache_key),
                request.tenant_id.clone(),
                request.product_id.clone(),
                request.method.clone(),
                request.path.clone(),
                format!("event:{}", request.event_type),
            );
            let response = self.enqueue_validation(enqueue_request).await;
            if !response.accepted
                && let Some(error) = response.error
            {
                warn!(error = %error.message(), "Failed to enqueue validation from observation");
            }
        }
        ObservationResponse {
            success: true,
            error: None,
        }
    }

    /// Flushes accumulated in-memory observation deltas in batches using `UNNEST` upsert.
    ///
    /// # Errors
    ///
    /// 数据库批量写入失败时返回错误（同时将未落库的 `hit_count_delta` 回滚到内存以便下次重试）。
    pub async fn flush_dirty_runtime_decisions(&self) -> Result<usize> {
        let keys: Vec<String> = {
            let mut guard = self.dirty_keys.lock();
            guard.drain().collect()
        };
        if keys.is_empty() {
            return Ok(0);
        }
        let mut items = Vec::with_capacity(keys.len());
        for key in &keys {
            if let Some(cell) = self.runtime_state.get(key) {
                let mut state = cell.lock();
                items.push(snapshot_flush_item(&mut state, true));
            }
        }
        if items.is_empty() {
            return Ok(0);
        }
        let mut flushed = 0usize;
        for chunk in items.chunks(BATCH_UPSERT_CHUNK_SIZE) {
            if let Err(error) = self.repo.batch_upsert_runtime_decisions(chunk).await {
                // Requeue deltas for the failed chunk so hit counts are never dropped.
                let mut dirty = self.dirty_keys.lock();
                for item in chunk {
                    if let Some(cell) = self.runtime_state.get(&item.decision.cache_key) {
                        let mut state = cell.lock();
                        state.pending_hit_delta =
                            state.pending_hit_delta.saturating_add(item.hit_count_delta);
                    }
                    dirty.insert(item.decision.cache_key.clone());
                }
                return Err(error);
            }
            flushed += chunk.len();
        }
        Ok(flushed)
    }

    pub async fn get_runtime_decision(
        &self,
        request: RuntimeDecisionRequest,
    ) -> RuntimeDecisionResponse {
        let key = build_runtime_decision_cache_key(&request);
        if let Some(cell) = self.runtime_state.get(&key) {
            let decision = cell.lock().decision.clone();
            return RuntimeDecisionResponse {
                available: true,
                decision: Some(decision),
                error: None,
            };
        }
        match self.repo.get_runtime_decision(&key).await {
            Ok(Some(restored)) => {
                let decision = restored.decision.clone();
                self.runtime_state
                    .insert(key, Arc::new(Mutex::new(state_from_restored(restored))));
                RuntimeDecisionResponse {
                    available: true,
                    decision: Some(decision),
                    error: None,
                }
            }
            Ok(None) => {
                let cell = self.runtime_state.get_with_by_ref(&key, || {
                    Arc::new(Mutex::new(RuntimeDecisionState::new(
                        &request,
                        &self.config.runtime,
                        now_unix_ms(),
                    )))
                });
                let decision = cell.lock().decision.clone();
                self.mark_dirty(&key);
                RuntimeDecisionResponse {
                    available: true,
                    decision: Some(decision),
                    error: None,
                }
            }
            Err(error) => RuntimeDecisionResponse {
                available: false,
                decision: None,
                error: Some(mazbri_rpc::RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
        }
    }

    pub async fn enqueue_validation(
        &self,
        mut request: ValidationEnqueueRequest,
    ) -> ValidationEnqueueResponse {
        request.cache_key = bounded_validation_cache_key(&request.cache_key);
        match self.repo.enqueue_validation_job(&request).await {
            Ok(job_id) => ValidationEnqueueResponse {
                accepted: job_id.is_some(),
                job_id: job_id.map(|id| id.to_string()),
                error: None,
            },
            Err(error) => ValidationEnqueueResponse {
                accepted: false,
                job_id: None,
                error: Some(mazbri_rpc::RpcError::ServiceUnavailable {
                    service: mazbri_core::ServiceName::CbproExt.as_str().into(),
                    message: error.to_string(),
                }),
            },
        }
    }

    pub async fn report_validation_result(
        &self,
        request: ValidationResultRequest,
    ) -> ValidationResultResponse {
        let key = canonical_runtime_decision_key(
            &request.tenant_id,
            &request.product_id,
            &request.method,
            &request.path,
            &request.cache_key,
        );
        let flush_item = self.runtime_state.get(&key).map(|cell| {
            let mut state = cell.lock();
            state.mark_validated(request.message.clone(), now_unix_ms());
            snapshot_flush_item(&mut state, true)
        });
        if let Some(item) = flush_item
            && let Err(error) = self.repo.upsert_runtime_decision(&item).await
        {
            if let Some(cell) = self.runtime_state.get(&key) {
                let mut state = cell.lock();
                state.pending_hit_delta =
                    state.pending_hit_delta.saturating_add(item.hit_count_delta);
            }
            self.mark_dirty(&key);
            warn!(error = %error, cache_key = %key, "Failed to persist validation result");
        }
        if let Err(error) = self
            .repo
            .mark_validation_result(
                &request,
                if request.success {
                    "completed"
                } else {
                    "failed"
                },
            )
            .await
        {
            warn!(error = %error, cache_key = %key, "Failed to record validation job result");
        }
        ValidationResultResponse {
            recorded: true,
            error: None,
        }
    }

    /// Claims up to `max_inflight` validation jobs (including stale `'running'` jobs whose
    /// `locked_until` expired) and executes them concurrently up to `worker_count`.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn process_validation_jobs(&self) -> Result<()> {
        if !self.config.validation.enabled {
            return Ok(());
        }
        let jobs = self
            .repo
            .claim_validation_jobs(
                i64::saturating_from(self.config.validation.max_inflight),
                i64::saturating_from(self.config.validation.lock_ttl_secs),
            )
            .await?;
        if jobs.is_empty() {
            return Ok(());
        }
        let concurrency = self.config.validation.worker_count.max(1);
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut set = JoinSet::new();
        for job in jobs {
            let permit = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| anyhow::anyhow!("validation semaphore closed: {e}"))?;
            let repo = Arc::clone(&self.repo);
            let cbpro_client = self.cbpro_client.clone();
            set.spawn(async move {
                let _permit = permit;
                process_validation_job(repo, cbpro_client, job).await
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(outcome)) => {
                    self.apply_validation_outcome(&outcome);
                }
                Ok(Err(error)) => {
                    warn!(error = %error, "Validation job processing failed");
                }
                Err(error) => {
                    warn!(error = %error, "Validation job task panicked or aborted");
                }
            }
        }
        Ok(())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn refresh_runtime_decisions_from_greptime(&self) -> Result<()> {
        let Some(client) = self.greptime_client.as_ref() else {
            return Ok(());
        };
        let snapshot = match client.query_latency_snapshot().await {
            Ok(Some(snapshot)) if snapshot.has_quantiles() => snapshot,
            Ok(_) => return Ok(()),
            Err(error) => {
                warn!(error = %error, "Greptime latency probe failed; skipping runtime decision update");
                return Ok(());
            }
        };

        let mut items = Vec::new();
        for (_key, cell) in &self.runtime_state {
            let mut state = cell.lock();
            if let Some(p50) = snapshot.p50_ms {
                state.decision.latency_baseline_ms =
                    mazbri_core::num::f64_to_u64(p50.round().max(1.0));
                state.decision.latency_p50_ms = state.decision.latency_baseline_ms;
            }
            if let Some(p75) = snapshot.p75_ms {
                state.decision.latency_p75_ms = mazbri_core::num::f64_to_u64(p75.round().max(1.0));
            }
            if let Some(p95) = snapshot.p95_ms {
                state.decision.latency_p95_ms = mazbri_core::num::f64_to_u64(p95.round().max(1.0));
            }
            items.push(snapshot_flush_item(&mut state, false));
        }
        for chunk in items.chunks(BATCH_UPSERT_CHUNK_SIZE) {
            if let Err(error) = self.repo.batch_upsert_runtime_decisions(chunk).await {
                warn!(error = %error, "Failed to batch-persist greptime refreshed runtime decisions");
            }
        }
        Ok(())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn refresh_runtime_decisions_from_db(&self) -> Result<()> {
        let rows = self.repo.restore_runtime_decisions().await?;
        for mut restored in rows {
            let key = if restored.decision.cache_key.len() == 64
                && restored
                    .decision
                    .cache_key
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
            {
                restored.decision.cache_key.to_ascii_lowercase()
            } else {
                canonical_runtime_decision_key(
                    &restored.decision.tenant_id,
                    &restored.decision.product_id,
                    &restored.decision.method,
                    &restored.decision.path,
                    &restored.decision.cache_key,
                )
            };
            restored.decision.cache_key.clone_from(&key);
            self.runtime_state
                .insert(key, Arc::new(Mutex::new(state_from_restored(restored))));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ClientsConfig, GreptimeConfig, RuntimeConfig, ServiceEndpoint, ValidationConfig,
    };

    fn test_config() -> CBProExtServiceConfig {
        let server: mazbri_core::ServerConfig =
            serde_json::from_str(r#"{"host":"127.0.0.1","port":9010}"#).expect("server cfg");
        CBProExtServiceConfig {
            server,
            platform_database: None,
            greptime: GreptimeConfig {
                enabled: false,
                ..GreptimeConfig::default()
            },
            runtime: RuntimeConfig {
                decision_ttl_ms: 5_000,
                max_runtime_entries: 1_000,
                default_latency_baseline_ms: 120,
            },
            validation: ValidationConfig {
                enabled: false,
                worker_count: 2,
                max_inflight: 4,
                job_poll_interval_ms: 500,
                lock_ttl_secs: 60,
                default_timeout_secs: 10,
            },
            clients: ClientsConfig {
                cbpro: ServiceEndpoint {
                    url: "127.0.0.1:9001".into(),
                    timeout_ms: 100,
                },
            },
            admin: mazbri_admin::AdminConfig::default(),
        }
    }

    #[tokio::test]
    async fn record_observation_accumulates_deltas_in_memory_and_flushes_cleanly() {
        let repo = Arc::new(CbProExtRepository::new(None));
        let manager = CbProExtManager::new(test_config(), repo, None, None);
        for _ in 0..5 {
            let resp = manager
                .record_observation(ObservationRequest {
                    event_type: "cbpro_cache_hit".into(),
                    request_id: "req-1".into(),
                    tenant_id: "t1".into(),
                    product_id: "p1".into(),
                    method: "GET".into(),
                    path: "/v1/item".into(),
                    cache_key: Some("k1".into()),
                    status: Some(200),
                    service_total_ms: Some(42),
                    response_hash: None,
                    response_size_bytes: None,
                    occurred_at_unix_ms: now_unix_ms(),
                })
                .await;
            assert!(resp.success);
        }
        let key = canonical_runtime_decision_key("t1", "p1", "GET", "/v1/item", "k1");
        {
            let cell = manager.runtime_state.get(&key).expect("state exists");
            let state = cell.lock();
            assert_eq!(state.hit_count, 5);
            assert_eq!(state.pending_hit_delta, 5);
            assert!(state.last_hit_at_unix_ms > 0);
        }
        let flushed = manager
            .flush_dirty_runtime_decisions()
            .await
            .expect("flush succeeds");
        assert_eq!(flushed, 1);
        let cell = manager.runtime_state.get(&key).expect("state exists");
        let state = cell.lock();
        assert_eq!(state.hit_count, 5);
        assert_eq!(state.pending_hit_delta, 0);
    }
}
