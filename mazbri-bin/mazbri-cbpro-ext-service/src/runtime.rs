use crate::config::RuntimeConfig;
use mazbri_rpc::{RuntimeDecision, RuntimeDecisionRequest};
use sha2::{Digest, Sha256};

const MAX_DB_PATH_CHARS: usize = 512;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Computes a deterministic fixed 64-character lowercase SHA-256 hex key for `runtime_decisions`
/// so arbitrary query/body/path lengths never exceed PostgreSQL's `VARCHAR(500)` / B-tree limit
/// and every read/write path resolves the exact same primary key.
#[must_use]
pub fn canonical_runtime_decision_key(
    tenant_id: &str,
    product_id: &str,
    method: &str,
    path: &str,
    raw_cache_key: &str,
) -> String {
    let method_upper = method.trim().to_ascii_uppercase();
    let mut hasher = Sha256::new();
    for segment in [
        tenant_id,
        product_id,
        method_upper.as_str(),
        path,
        raw_cache_key,
    ] {
        hasher.update((segment.len() as u64).to_be_bytes());
        hasher.update(segment.as_bytes());
    }
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
pub struct RuntimeDecisionState {
    pub decision: RuntimeDecision,
    pub hit_count: u64,
    pub pending_hit_delta: u64,
    pub hit_count_since_validate: u64,
    pub validate_every_hits: u64,
    pub max_validate_interval_secs: u64,
    pub baseline_ema_ms: f64,
    pub has_restored_quantiles: bool,
    pub last_hit_at_unix_ms: i64,
    pub last_validated_at_unix_ms: i64,
}

impl RuntimeDecisionState {
    #[must_use]
    pub fn new(request: &RuntimeDecisionRequest, config: &RuntimeConfig, now_unix_ms: i64) -> Self {
        let mut decision = build_default_runtime_decision(request, config);
        let baseline_ema_ms = mazbri_core::num::u64_to_f64(decision.latency_baseline_ms);
        decision.valid_until_unix_ms =
            now_unix_ms + mazbri_core::num::millis_i64(config.decision_ttl());
        decision.generated_at_unix_ms = now_unix_ms;
        Self {
            decision,
            hit_count: 0,
            pending_hit_delta: 0,
            hit_count_since_validate: 0,
            validate_every_hits: 10,
            max_validate_interval_secs: 300,
            baseline_ema_ms,
            has_restored_quantiles: false,
            last_hit_at_unix_ms: 0,
            last_validated_at_unix_ms: 0,
        }
    }

    pub fn apply_quantiles(&mut self, p50: u64, p75: u64, p95: u64) {
        self.decision.latency_p50_ms = p50;
        self.decision.latency_p75_ms = p75;
        self.decision.latency_p95_ms = p95;
        self.has_restored_quantiles = true;
    }

    pub fn observe(
        &mut self,
        event_type: &str,
        observed_ms: Option<u64>,
        quantiles: Option<(u64, u64, u64)>,
        config: &RuntimeConfig,
        now_unix_ms: i64,
    ) -> bool {
        if is_hit_event(event_type) {
            self.decision.hot_level = self.decision.hot_level.saturating_add(1).min(3);
            self.last_hit_at_unix_ms = now_unix_ms;
            self.hit_count = self.hit_count.saturating_add(1);
            self.pending_hit_delta = self.pending_hit_delta.saturating_add(1);
            self.hit_count_since_validate = self.hit_count_since_validate.saturating_add(1);
        }
        if event_type == "upstream_success"
            && let Some(sample_ms) = observed_ms
        {
            let ms_f64 = mazbri_core::num::u64_to_f64(sample_ms.max(1));
            self.baseline_ema_ms = (self.baseline_ema_ms * 0.8) + (ms_f64 * 0.2);
            let baseline = mazbri_core::num::f64_to_u64(
                self.baseline_ema_ms
                    .round()
                    .clamp(1.0, mazbri_core::num::u64_to_f64(u64::MAX)),
            );
            self.decision.latency_baseline_ms = baseline;
            if let Some((p50, p75, p95)) = quantiles {
                self.apply_quantiles(p50, p75, p95);
            } else if !self.has_restored_quantiles {
                self.decision.latency_p50_ms = baseline;
                self.decision.latency_p75_ms = baseline.saturating_add(baseline / 10);
                self.decision.latency_p95_ms = baseline.saturating_add(baseline / 4);
            }
            self.decision.current_ttl_secs = self
                .decision
                .current_ttl_secs
                .max((sample_ms / 1_000).max(1));
        }
        self.decision.validate_due = false;
        self.decision.valid_until_unix_ms =
            now_unix_ms + mazbri_core::num::millis_i64(config.decision_ttl());
        self.decision.generated_at_unix_ms = now_unix_ms;
        false
    }
}

#[must_use]
pub fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[must_use]
pub fn build_runtime_decision_cache_key(request: &RuntimeDecisionRequest) -> String {
    canonical_runtime_decision_key(
        &request.tenant_id,
        &request.product_id,
        &request.method,
        &request.path,
        &request.cache_key,
    )
}

#[must_use]
pub fn is_hit_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "cbpro_cache_hit" | "upstream_success" | "cbpro_fallback_hit"
    )
}

#[must_use]
pub fn build_default_runtime_decision(
    request: &RuntimeDecisionRequest,
    config: &RuntimeConfig,
) -> RuntimeDecision {
    let baseline = config.default_latency_baseline_ms.max(1);
    let now = now_unix_ms();
    let canonical_key = build_runtime_decision_cache_key(request);
    RuntimeDecision {
        cache_key: canonical_key,
        tenant_id: request.tenant_id.clone(),
        product_id: request.product_id.clone(),
        method: request.method.trim().to_ascii_uppercase(),
        path: truncate_chars(&request.path, MAX_DB_PATH_CHARS),
        mode: "fallback_only".to_string(),
        policy_version: request.policy_version.unwrap_or(0),
        latency_baseline_ms: baseline,
        latency_p50_ms: baseline,
        latency_p75_ms: baseline.saturating_add(baseline / 10),
        latency_p95_ms: baseline.saturating_add(baseline / 4),
        jitter_min_ms: 0,
        jitter_max_ms: 20,
        max_simulated_delay_ms: 1_000,
        current_ttl_secs: 300,
        validate_due: false,
        hot_level: 0,
        last_validation_status: None,
        valid_until_unix_ms: now + mazbri_core::num::millis_i64(config.decision_ttl()),
        generated_at_unix_ms: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_decision_key_is_always_64_hex_chars_even_for_huge_inputs() {
        let huge_path = format!("/v1/{}", "a".repeat(8_192));
        let huge_raw = "q=".to_string() + &"b".repeat(16_384);
        let k = canonical_runtime_decision_key("t-1", "8000000001", "post", &huge_path, &huge_raw);
        assert_eq!(k.len(), 64);
        assert!(k.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            k,
            canonical_runtime_decision_key("t-1", "8000000001", "POST", &huge_path, &huge_raw)
        );
        assert_ne!(
            k,
            canonical_runtime_decision_key("t-2", "8000000001", "POST", &huge_path, &huge_raw)
        );
    }
}
