use crate::config::CBProExtServiceConfig;
use crate::db::{CbProExtRepository, RestoredRuntimeDecision, RuntimeDecisionFlushItem};
use crate::runtime::{
    RuntimeDecisionState, build_runtime_decision_cache_key, canonical_runtime_decision_key,
    now_unix_ms,
};
use anyhow::Result;
use dashmap::DashMap;
use mazbri_rpc::{
    ObservationRequest, ObservationResponse, RuntimeDecisionRequest, RuntimeDecisionResponse,
};
use moka::sync::Cache;
use parking_lot::Mutex;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

const RUNTIME_STATE_IDLE_SECS: u64 = 600;
const BATCH_UPSERT_CHUNK_SIZE: usize = 500;
const PRODUCT_WIRE_SAMPLE_CAP: usize = 256;
const MIN_QUANTILE_SAMPLES: usize = 8;

type ProductPathKey = (String, String, String);

pub struct CbProExtManager {
    config: CBProExtServiceConfig,
    repo: Arc<CbProExtRepository>,
    runtime_state: Cache<String, Arc<Mutex<RuntimeDecisionState>>>,
    dirty_keys: Mutex<HashSet<String>>,
    product_wire_samples: DashMap<ProductPathKey, VecDeque<u64>>,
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
        has_restored_quantiles: true,
        last_hit_at_unix_ms: restored.last_hit_at_unix_ms,
        last_validated_at_unix_ms: restored.last_validated_at_unix_ms,
    }
}

fn compute_quantiles_from_deque(samples: &VecDeque<u64>) -> Option<(u64, u64, u64)> {
    let n = samples.len();
    if n < MIN_QUANTILE_SAMPLES {
        return None;
    }
    let mut sorted: Vec<u64> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = |pct: usize| -> usize { (n * pct).div_ceil(100).saturating_sub(1).min(n - 1) };
    Some((sorted[idx(50)], sorted[idx(75)], sorted[idx(95)]))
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
    pub fn new(config: CBProExtServiceConfig, repo: Arc<CbProExtRepository>) -> Self {
        let max_cap = u64::try_from(config.runtime.max_runtime_entries.max(1)).unwrap_or(100_000);
        let runtime_state = Cache::builder()
            .max_capacity(max_cap)
            .time_to_idle(Duration::from_secs(RUNTIME_STATE_IDLE_SECS))
            .build();
        Self {
            config,
            repo,
            runtime_state,
            dirty_keys: Mutex::new(HashSet::new()),
            product_wire_samples: DashMap::new(),
        }
    }

    fn mark_dirty(&self, key: &str) {
        self.dirty_keys.lock().insert(key.to_string());
    }

    fn push_product_wire_sample(
        &self,
        product_id: &str,
        method: &str,
        path: &str,
        observed_ms: u64,
    ) -> Option<(u64, u64, u64)> {
        let key = (
            product_id.to_string(),
            method.trim().to_ascii_uppercase(),
            path.to_string(),
        );
        let mut entry = self.product_wire_samples.entry(key).or_default();
        if entry.len() >= PRODUCT_WIRE_SAMPLE_CAP {
            entry.pop_front();
        }
        entry.push_back(observed_ms.max(1));
        compute_quantiles_from_deque(&entry)
    }

    fn current_product_quantiles(
        &self,
        product_id: &str,
        method: &str,
        path: &str,
    ) -> Option<(u64, u64, u64)> {
        let key = (
            product_id.to_string(),
            method.trim().to_ascii_uppercase(),
            path.to_string(),
        );
        self.product_wire_samples
            .get(&key)
            .and_then(|entry| compute_quantiles_from_deque(&entry))
    }

    pub fn record_observation(&self, request: &ObservationRequest) -> ObservationResponse {
        let (observed_ms, quantiles) = if request.event_type == "upstream_success" {
            let ms = request
                .upstream_wire_us
                .map(|us| (us / 1_000).max(1))
                .or_else(|| request.service_total_ms.map(|ms| ms.max(1)));
            let q = ms.and_then(|sample| {
                self.push_product_wire_sample(
                    &request.product_id,
                    &request.method,
                    &request.path,
                    sample,
                )
            });
            (ms, q)
        } else {
            (None, None)
        };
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
        {
            let mut state = cell.lock();
            state.observe(
                &request.event_type,
                observed_ms,
                quantiles,
                &self.config.runtime,
                now_unix_ms(),
            );
        }
        self.mark_dirty(&runtime_key);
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
        self.flush_dirty_runtime_decisions_with(|chunk| {
            let repo = Arc::clone(&self.repo);
            let owned = chunk.to_vec();
            async move { repo.batch_upsert_runtime_decisions(&owned).await }
        })
        .await
    }

    async fn flush_dirty_runtime_decisions_with<F, Fut>(&self, mut flush_chunk: F) -> Result<usize>
    where
        F: FnMut(&[RuntimeDecisionFlushItem]) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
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
            if let Err(error) = flush_chunk(chunk).await {
                // Requeue deltas for the failed chunk AND all remaining uncommitted chunks.
                let mut dirty = self.dirty_keys.lock();
                for item in &items[flushed..] {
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
                // Use get_with_by_ref so concurrent record_observation entries and their
                // pending_hit_delta are never overwritten by a cold DB read.
                let cell = self
                    .runtime_state
                    .get_with_by_ref(&key, || Arc::new(Mutex::new(state_from_restored(restored))));
                let decision = cell.lock().decision.clone();
                RuntimeDecisionResponse {
                    available: true,
                    decision: Some(decision),
                    error: None,
                }
            }
            Ok(None) => {
                let quantiles = self.current_product_quantiles(
                    &request.product_id,
                    &request.method,
                    &request.path,
                );
                let cell = self.runtime_state.get_with_by_ref(&key, || {
                    let mut state =
                        RuntimeDecisionState::new(&request, &self.config.runtime, now_unix_ms());
                    if let Some((p50, p75, p95)) = quantiles {
                        state.apply_quantiles(p50, p75, p95);
                    }
                    Arc::new(Mutex::new(state))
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

    /// Restores cached runtime decisions from PostgreSQL into memory.
    ///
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
    use crate::config::RuntimeConfig;

    fn test_config() -> CBProExtServiceConfig {
        let server: mazbri_core::ServerConfig =
            serde_json::from_str(r#"{"host":"127.0.0.1","port":9010}"#).expect("server cfg");
        let platform_database: mazbri_core::DatabaseConfig = serde_json::from_str(
            r#"{"host":"127.0.0.1","port":5432,"name":"mazbri_platform","username":"u","password":"p"}"#,
        )
        .expect("db cfg");
        CBProExtServiceConfig {
            server,
            platform_database,
            runtime: RuntimeConfig {
                decision_ttl_ms: 5_000,
                max_runtime_entries: 1_000,
                default_latency_baseline_ms: 120,
            },
            admin: mazbri_admin::AdminConfig::default(),
            redis: None,
            payload_vault: None,
            payload_archive: None,
            ssrf: mazbri_core::net::SsrfConfig::default(),
        }
    }

    #[tokio::test]
    async fn record_observation_accumulates_deltas_in_memory_and_flushes_cleanly() {
        let repo = Arc::new(CbProExtRepository::new(None));
        let manager = CbProExtManager::new(test_config(), repo);
        for _ in 0..5 {
            let resp = manager.record_observation(&ObservationRequest {
                event_type: "cbpro_cache_hit".into(),
                request_id: "req-1".into(),
                tenant_id: "t1".into(),
                product_id: "p1".into(),
                method: "GET".into(),
                path: "/v1/item".into(),
                cache_key: Some("k1".into()),
                status: Some(200),
                service_total_ms: Some(999),
                response_hash: None,
                response_size_bytes: None,
                occurred_at_unix_ms: now_unix_ms(),
                upstream_wire_us: None,
            });
            assert!(resp.success);
        }
        let key = canonical_runtime_decision_key("t1", "p1", "GET", "/v1/item", "k1");
        {
            let cell = manager.runtime_state.get(&key).expect("state exists");
            let state = cell.lock();
            assert_eq!(state.hit_count, 5);
            assert_eq!(state.pending_hit_delta, 5);
            assert!(state.last_hit_at_unix_ms > 0);
            assert_eq!(state.decision.latency_baseline_ms, 120);
            assert!(!state.decision.validate_due);
        }
        let resp = manager.record_observation(&ObservationRequest {
            event_type: "upstream_success".into(),
            request_id: "req-2".into(),
            tenant_id: "t1".into(),
            product_id: "p1".into(),
            method: "GET".into(),
            path: "/v1/item".into(),
            cache_key: Some("k1".into()),
            status: Some(200),
            service_total_ms: Some(40),
            response_hash: None,
            response_size_bytes: None,
            occurred_at_unix_ms: now_unix_ms(),
            upstream_wire_us: None,
        });
        assert!(resp.success);
        {
            let cell = manager.runtime_state.get(&key).expect("state exists");
            let state = cell.lock();
            assert_eq!(state.decision.latency_baseline_ms, 104);
        }
        let flushed = manager
            .flush_dirty_runtime_decisions()
            .await
            .expect("flush succeeds");
        assert_eq!(flushed, 1);
        let cell = manager.runtime_state.get(&key).expect("state exists");
        let state = cell.lock();
        assert_eq!(state.hit_count, 6);
        assert_eq!(state.pending_hit_delta, 0);
    }

    #[tokio::test]
    async fn product_wire_sliding_window_computes_real_quantiles_across_cache_keys_and_caps_at_256()
    {
        let repo = Arc::new(CbProExtRepository::new(None));
        let manager = CbProExtManager::new(test_config(), repo);

        // Push 10 samples across distinct cache_keys under the same (product_id, method, path):
        // [10, 20, 30, 40, 50, 60, 70, 80, 90, 100] ms (encoded as microseconds).
        for i in 1_u64..=10 {
            let resp = manager.record_observation(&ObservationRequest {
                event_type: "upstream_success".into(),
                request_id: format!("req-{i}"),
                tenant_id: if i % 2 == 0 { "t1" } else { "t2" }.into(),
                product_id: "8000000001".into(),
                method: "post".into(),
                path: "/v1/credit".into(),
                cache_key: Some(format!("fp-{i}")),
                status: Some(200),
                service_total_ms: Some(9_999),
                response_hash: None,
                response_size_bytes: None,
                occurred_at_unix_ms: now_unix_ms(),
                upstream_wire_us: Some(i * 10_000),
            });
            assert!(resp.success);
        }

        // 10th sample triggered exact quantiles on fp-10.
        let key10 =
            canonical_runtime_decision_key("t1", "8000000001", "POST", "/v1/credit", "fp-10");
        {
            let cell = manager.runtime_state.get(&key10).expect("fp-10 state");
            let state = cell.lock();
            assert_eq!(state.decision.latency_p50_ms, 50);
            assert_eq!(state.decision.latency_p75_ms, 80);
            assert_eq!(state.decision.latency_p95_ms, 100);
        }

        // A brand-new cache_key immediately inherits product-level quantiles on get_runtime_decision.
        let new_resp = manager
            .get_runtime_decision(RuntimeDecisionRequest {
                tenant_id: "t3".into(),
                product_id: "8000000001".into(),
                method: "POST".into(),
                path: "/v1/credit".into(),
                cache_key: "fp-brand-new".into(),
                policy_version: None,
            })
            .await;
        assert!(new_resp.available);
        let decision = new_resp.decision.expect("decision");
        assert_eq!(decision.latency_p50_ms, 50);
        assert_eq!(decision.latency_p75_ms, 80);
        assert_eq!(decision.latency_p95_ms, 100);

        // Push 300 more samples of 200ms -> window evicts the initial 10..100ms samples and caps at 256.
        for i in 11_u64..=310 {
            let _ = manager.record_observation(&ObservationRequest {
                event_type: "upstream_success".into(),
                request_id: format!("req-{i}"),
                tenant_id: "t1".into(),
                product_id: "8000000001".into(),
                method: "POST".into(),
                path: "/v1/credit".into(),
                cache_key: Some("fp-hot".into()),
                status: Some(200),
                service_total_ms: None,
                response_hash: None,
                response_size_bytes: None,
                occurred_at_unix_ms: now_unix_ms(),
                upstream_wire_us: Some(200_000),
            });
        }
        let sample_len = manager
            .product_wire_samples
            .get(&(
                "8000000001".to_string(),
                "POST".to_string(),
                "/v1/credit".to_string(),
            ))
            .expect("window exists")
            .len();
        assert_eq!(sample_len, PRODUCT_WIRE_SAMPLE_CAP);
        let key_hot =
            canonical_runtime_decision_key("t1", "8000000001", "POST", "/v1/credit", "fp-hot");
        let hot_state = manager.runtime_state.get(&key_hot).expect("fp-hot state");
        let d = &hot_state.lock().decision;
        assert_eq!(d.latency_p50_ms, 200);
        assert_eq!(d.latency_p75_ms, 200);
        assert_eq!(d.latency_p95_ms, 200);
    }

    #[tokio::test]
    async fn multi_chunk_flush_failure_restores_all_remaining_chunks_and_dirty_keys() {
        let repo = Arc::new(CbProExtRepository::new(None));
        let mut cfg = test_config();
        cfg.runtime.max_runtime_entries = BATCH_UPSERT_CHUNK_SIZE * 4;
        let manager = CbProExtManager::new(cfg, repo);
        let total = BATCH_UPSERT_CHUNK_SIZE * 2 + 17;
        for i in 0..total {
            let resp = manager.record_observation(&ObservationRequest {
                event_type: "cbpro_cache_hit".into(),
                request_id: format!("req-hit-{i}"),
                tenant_id: "t1".into(),
                product_id: "8000000001".into(),
                method: "POST".into(),
                path: "/v1/credit".into(),
                cache_key: Some(format!("fp-chunk-{i}")),
                status: Some(200),
                service_total_ms: Some(10),
                response_hash: None,
                response_size_bytes: None,
                occurred_at_unix_ms: now_unix_ms(),
                upstream_wire_us: None,
            });
            assert!(resp.success);
        }

        let mut chunk_idx = 0usize;
        let err = manager
            .flush_dirty_runtime_decisions_with(|_chunk| {
                chunk_idx += 1;
                let fail = chunk_idx == 2;
                async move {
                    if fail {
                        anyhow::bail!("simulated chunk 2 DB failure");
                    }
                    Ok(())
                }
            })
            .await
            .expect_err("chunk 2 failure must propagate");
        assert!(err.to_string().contains("simulated chunk 2"));

        let remaining = total - BATCH_UPSERT_CHUNK_SIZE;
        assert_eq!(
            manager.dirty_keys.lock().len(),
            remaining,
            "all remaining uncommitted chunks (2 and 3) must remain dirty"
        );
        let restored_pending: u64 = manager
            .runtime_state
            .iter()
            .map(|(_, cell)| cell.lock().pending_hit_delta)
            .sum();
        assert_eq!(
            restored_pending,
            remaining as u64,
            "pending_hit_delta must be restored for every uncommitted chunk"
        );
    }
}
