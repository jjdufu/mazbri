use super::commands::ControlCommandStore;
use super::metrics::{
    GATEWAY_QUOTA_USAGE_RATIO, LOCAL_RATELIMIT_CHECK_DURATION_SECONDS,
    LOCAL_RATELIMIT_DECISIONS_TOTAL, LOCAL_RATELIMIT_USAGE_FLUSH_TOTAL,
};
use super::refresher;
use super::snapshot::{
    EnforcementMode, StalePolicy, TenantPolicySnapshot, TenantPolicySnapshotStore,
};
use super::token_bucket::TokenBucket;
use super::usage_buffer::{UsageDeltaBuffer, UsageDeltaRecord};
use crate::config::ServiceEndpoint;
use crate::tarpc_client::TarpcClientPool;
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::ratelimit::UsageDelta;
use moka::sync::Cache;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;
use uuid::Uuid;

/// Burst window for bandwidth token bucket (seconds of traffic allowed as burst).
const BANDWIDTH_BURST_SECS: u64 = 1;
const BUCKET_CACHE_MAX_CAPACITY: u64 = 200_000;
const BUCKET_IDLE_TTL_SECS: u64 = 600;

/// Per-check constants shared by every decision path.
#[derive(Debug, Clone, Copy)]
struct DecisionMeta {
    policy_version: i64,
    snapshot_age_ms: u64,
    started_at: Instant,
    bytes_in: i64,
}

struct UsagePush {
    policy_version: i64,
    snapshot_age_ms: u64,
    degraded: bool,
    allowed: bool,
    reason: Option<String>,
    bytes_in: i64,
    bytes_out: i64,
}

/// 租户请求配额的当前状态，按 IETF draft-ietf-httpapi-ratelimit-headers 回写
/// `RateLimit-Policy` / `RateLimit` 响应头。令牌桶语义：`limit` 为桶容量（突发上限），
/// `window_secs` 为空桶补满所需秒数，`reset_secs` 为当前补满还需的秒数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaState {
    pub limit: u64,
    pub window_secs: u64,
    pub remaining: u64,
    pub reset_secs: u64,
}

impl QuotaState {
    /// 策略名（响应头里的 policy item key）。
    pub const POLICY: &'static str = "tenant";

    /// `RateLimit-Policy` 头的值，例：`"tenant";q=1000;w=1`。
    #[must_use]
    pub fn policy_header(&self) -> String {
        format!(
            "\"{}\";q={};w={}",
            Self::POLICY,
            self.limit,
            self.window_secs
        )
    }

    /// `RateLimit` 头的值，例：`"tenant";r=998;t=1`。
    #[must_use]
    pub fn ratelimit_header(&self) -> String {
        format!(
            "\"{}\";r={};t={}",
            Self::POLICY,
            self.remaining,
            self.reset_secs
        )
    }
}

/// 单个令牌桶检查通过后的余量。
#[derive(Debug, Clone, Copy)]
struct BucketQuota {
    remaining: u64,
    reset_secs: u64,
}

#[derive(Debug, Clone)]
pub struct LocalRateLimitInput {
    pub tenant_id: Uuid,
    pub product_id: Option<Arc<str>>,
    pub api_endpoint: String,
    pub client_ip: String,
    /// Estimated request body bytes (e.g. Content-Length). `0` skips ingress bandwidth pre-debit.
    pub request_bytes: u64,
}

/// Carried from ratelimit middleware to proxy completion for bandwidth settle + usage bytes.
#[derive(Debug, Clone, Copy)]
pub struct BandwidthPrepaid {
    pub prepaid_request_bytes: u64,
    pub bandwidth_enabled: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TransferRecord {
    pub tenant_id: Uuid,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub prepaid_request_bytes: u64,
    /// When false, bandwidth bucket settle is skipped (policy had no bandwidth limit).
    pub bandwidth_enabled: bool,
}

#[derive(Debug, Clone)]
pub enum LocalRateLimitDecision {
    Allow {
        degraded: bool,
        prepaid_request_bytes: u64,
        bandwidth_enabled: bool,
        /// 租户请求配额（策略关闭等未经过令牌桶的放行为 `None`）。
        quota: Option<QuotaState>,
    },
    Deny {
        retry_after_ms: u64,
        reason: String,
        /// 租户请求配额（仅租户 QPS 拒绝时有值，`remaining=0`）。
        quota: Option<QuotaState>,
    },
}

impl LocalRateLimitDecision {
    #[must_use]
    fn with_quota(mut self, value: QuotaState) -> Self {
        match &mut self {
            Self::Allow { quota, .. } | Self::Deny { quota, .. } => *quota = Some(value),
        }
        self
    }

    /// 本次判定携带的租户配额（中间件直接解构字段，这里供单测断言）。
    #[cfg(test)]
    #[must_use]
    pub fn quota(&self) -> Option<QuotaState> {
        match self {
            Self::Allow { quota, .. } | Self::Deny { quota, .. } => *quota,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BucketSpec {
    capacity: u64,
    refill_per_sec: f64,
}

#[derive(Debug)]
struct BucketCell {
    spec: BucketSpec,
    bucket: TokenBucket,
    last_seen: Instant,
}

impl BucketCell {
    fn new(spec: BucketSpec, now: Instant) -> Self {
        let bucket = TokenBucket::new(spec.capacity, spec.refill_per_sec, now);
        Self {
            spec,
            bucket,
            last_seen: now,
        }
    }

    fn refresh_if_needed(&mut self, spec: &BucketSpec, now: Instant) {
        if self.spec.capacity != spec.capacity
            || (self.spec.refill_per_sec - spec.refill_per_sec).abs() > 0.0001
        {
            self.spec = *spec;
            self.bucket.reset(spec.capacity, spec.refill_per_sec, now);
        }
        self.last_seen = now;
    }

    fn allow_or_retry_after(&mut self, amount: u64, now: Instant) -> Result<BucketQuota, u64> {
        if self.bucket.try_consume(amount, now) {
            Ok(BucketQuota {
                remaining: self.bucket.remaining(),
                reset_secs: self.bucket.secs_to_full(),
            })
        } else {
            Err(self.bucket.retry_after_ms(amount, now))
        }
    }

    fn consume_up_to(&mut self, amount: u64, now: Instant) {
        let _ = self.bucket.consume_up_to(amount, now);
        self.last_seen = now;
    }

    fn usage_ratio(&self) -> f64 {
        self.bucket.usage_ratio()
    }
}

#[derive(Clone)]
pub struct LocalRateLimitEngine {
    gateway_id: Arc<str>,
    snapshots: Arc<TenantPolicySnapshotStore>,
    buckets: Cache<String, Arc<Mutex<BucketCell>>>,
    usage_buffer: UsageDeltaBuffer,
    commands: ControlCommandStore,
    bucket_idle_ttl: Duration,
}

impl LocalRateLimitEngine {
    pub fn new(gateway_id: impl Into<String>) -> Self {
        let default_snapshot = TenantPolicySnapshot {
            tenant_id: Uuid::nil(),
            version: 0,
            enabled: true,
            enforcement_mode: EnforcementMode::LocalEnforced,
            stale_policy: StalePolicy::StaleAllow,
            max_snapshot_age_secs: 300,
            tenant_qps: 1000,
            tenant_burst: 1000,
            client_ip_qps: 1000,
            client_ip_burst: 1000,
            bandwidth_bps: 0,
            api_limits: std::collections::HashMap::default(),
            fetched_at: Instant::now(),
        };
        let bucket_idle_ttl = Duration::from_secs(BUCKET_IDLE_TTL_SECS);
        let buckets = Cache::builder()
            .max_capacity(BUCKET_CACHE_MAX_CAPACITY)
            .time_to_idle(bucket_idle_ttl)
            .build();
        Self {
            gateway_id: Arc::from(gateway_id.into()),
            snapshots: Arc::new(TenantPolicySnapshotStore::new(default_snapshot)),
            buckets,
            usage_buffer: UsageDeltaBuffer::new(100_000),
            commands: ControlCommandStore::new(),
            bucket_idle_ttl,
        }
    }

    #[must_use]
    pub fn usage_buffer(&self) -> &UsageDeltaBuffer {
        &self.usage_buffer
    }

    #[must_use]
    pub fn gateway_id(&self) -> &str {
        &self.gateway_id
    }

    fn bucket_key(scope: &str, tenant_id: Uuid, key: &str) -> String {
        format!("{scope}:{tenant_id}:{key}")
    }

    fn bandwidth_bucket_key(tenant_id: Uuid) -> String {
        Self::bucket_key("bandwidth", tenant_id, "")
    }

    fn load_or_create_bucket(
        &self,
        key: String,
        spec: &BucketSpec,
        now: Instant,
    ) -> Arc<Mutex<BucketCell>> {
        self.buckets
            .get_with(key, || Arc::new(Mutex::new(BucketCell::new(*spec, now))))
    }

    fn check_bucket_amount(
        &self,
        key: String,
        spec: BucketSpec,
        amount: u64,
        now: Instant,
    ) -> Result<BucketQuota, u64> {
        let dimension = key
            .split_once(':')
            .map_or_else(|| "unknown".to_string(), |(d, _)| d.to_string());
        let bucket = self.load_or_create_bucket(key, &spec.clone(), now);
        let mut guard = bucket.lock();
        guard.refresh_if_needed(&spec, now);
        let result = guard.allow_or_retry_after(amount, now);
        GATEWAY_QUOTA_USAGE_RATIO
            .with_label_values(&[dimension.as_str()])
            .set(guard.usage_ratio());
        result
    }

    fn check_bucket(
        &self,
        key: String,
        spec: BucketSpec,
        now: Instant,
    ) -> Result<BucketQuota, u64> {
        self.check_bucket_amount(key, spec, 1, now)
    }

    fn bandwidth_spec(bytes_per_sec: u64) -> BucketSpec {
        let refill = bytes_per_sec.max(1);
        BucketSpec {
            capacity: refill.saturating_mul(BANDWIDTH_BURST_SECS).max(1),
            refill_per_sec: mazbri_core::num::u64_to_f64(refill),
        }
    }

    fn build_spec(capacity: u64, qps: u64) -> BucketSpec {
        BucketSpec {
            capacity: capacity.max(1),
            refill_per_sec: mazbri_core::num::u64_to_f64(qps.max(1)),
        }
    }

    fn push_usage(&self, input: &LocalRateLimitInput, rec: UsagePush) {
        if rec.allowed && !rec.degraded {
            return;
        }
        let delta = UsageDelta {
            gateway_id: self.gateway_id.to_string(),
            tenant_id: input.tenant_id.to_string(),
            policy_version: rec.policy_version,
            product_id: input.product_id.as_deref().unwrap_or_default().to_string(),
            api_endpoint: input.api_endpoint.clone(),
            client_ip: Some(input.client_ip.clone()),
            window_start_unix: chrono::Utc::now().timestamp(),
            window_secs: 1,
            allowed_count: i64::from(rec.allowed),
            denied_count: i64::from(!rec.allowed),
            bytes_in: rec.bytes_in,
            bytes_out: rec.bytes_out,
            snapshot_age_ms: i64::saturating_from(rec.snapshot_age_ms),
            degraded: rec.degraded,
            degrade_reason: rec.reason,
        };
        self.usage_buffer.record(delta);
    }

    fn observe_only(snapshot: &TenantPolicySnapshot) -> bool {
        matches!(snapshot.enforcement_mode, EnforcementMode::ObserveOnly)
    }

    fn record_decision(decision: &str, degraded: bool, reason: &str, started_at: Instant) {
        let degraded_label = if degraded { "true" } else { "false" };
        LOCAL_RATELIMIT_DECISIONS_TOTAL
            .with_label_values(&[decision, "local", degraded_label, reason])
            .inc();
        LOCAL_RATELIMIT_CHECK_DURATION_SECONDS
            .with_label_values(&[decision, degraded_label])
            .observe(started_at.elapsed().as_secs_f64());
    }

    /// Usage push + decision metric + `Deny` result for a rejected check.
    fn deny(
        &self,
        input: &LocalRateLimitInput,
        meta: DecisionMeta,
        degraded: bool,
        reason: &str,
        retry_after_ms: u64,
    ) -> LocalRateLimitDecision {
        self.push_usage(
            input,
            UsagePush {
                policy_version: meta.policy_version,
                snapshot_age_ms: meta.snapshot_age_ms,
                degraded,
                allowed: false,
                reason: Some(reason.to_string()),
                bytes_in: meta.bytes_in,
                bytes_out: 0,
            },
        );
        Self::record_decision("deny", degraded, reason, meta.started_at);
        LocalRateLimitDecision::Deny {
            retry_after_ms,
            reason: reason.to_string(),
            quota: None,
        }
    }

    fn scaled(value: u64, multiplier: f64) -> u64 {
        mazbri_core::num::f64_to_u64(
            (mazbri_core::num::u64_to_f64(value) * multiplier)
                .round()
                .max(1.0),
        )
    }

    /// 默认策略（`tenant_id.is_nil()`）在控制面同步正常时属于正常兜底，不算降级；
    /// 仅当同步距今超过 `max_snapshot_age_secs` 或租户快照本身过期时才判定为陈旧/降级。
    fn is_snapshot_stale(&self, snapshot: &TenantPolicySnapshot) -> bool {
        if snapshot.tenant_id.is_nil() {
            self.snapshots.seconds_since_last_sync()
                > mazbri_core::num::u64_to_f64(snapshot.max_snapshot_age_secs)
        } else {
            snapshot.is_stale()
        }
    }

    /// Pre-checks before token buckets: deny-until command, disabled policy, stale, deny-all.
    /// Returns `Ok(degraded)` to continue or the final decision.
    fn check_policy_state(
        &self,
        input: &LocalRateLimitInput,
        snapshot: &TenantPolicySnapshot,
        meta: DecisionMeta,
    ) -> Result<bool, LocalRateLimitDecision> {
        let stale = self.is_snapshot_stale(snapshot);
        let mut degraded = stale;
        let now_unix = chrono::Utc::now().timestamp();
        if let Some(deny_until_unix) = self.commands.is_denied(input.tenant_id, now_unix)
            && deny_until_unix > now_unix
        {
            let retry_after_ms = u64::saturating_from((deny_until_unix - now_unix).max(1)) * 1000;
            return Err(self.deny(input, meta, true, "deny_until", retry_after_ms));
        }
        if !snapshot.enabled {
            if degraded {
                self.push_usage(
                    input,
                    UsagePush {
                        policy_version: meta.policy_version,
                        snapshot_age_ms: meta.snapshot_age_ms,
                        degraded,
                        allowed: true,
                        reason: Some("disabled_policy".to_string()),
                        bytes_in: 0,
                        bytes_out: 0,
                    },
                );
            }
            Self::record_decision("allow", degraded, "disabled", meta.started_at);
            return Err(LocalRateLimitDecision::Allow {
                degraded,
                prepaid_request_bytes: 0,
                bandwidth_enabled: false,
                quota: None,
            });
        }
        if stale {
            match snapshot.stale_policy {
                StalePolicy::StaleDeny => {
                    return Err(self.deny(input, meta, true, "snapshot_stale", 1000));
                }
                StalePolicy::StaleAllow => degraded = true,
            }
        }
        if matches!(snapshot.enforcement_mode, EnforcementMode::DenyAll) {
            return Err(self.deny(input, meta, true, "deny_all", 1000));
        }
        Ok(degraded)
    }

    fn observe_allow(
        &self,
        input: &LocalRateLimitInput,
        snapshot: &TenantPolicySnapshot,
        meta: DecisionMeta,
        reason: &'static str,
        quota: QuotaState,
    ) -> LocalRateLimitDecision {
        self.push_usage(
            input,
            UsagePush {
                policy_version: meta.policy_version,
                snapshot_age_ms: meta.snapshot_age_ms,
                degraded: true,
                allowed: true,
                reason: Some(reason.to_string()),
                bytes_in: meta.bytes_in,
                bytes_out: 0,
            },
        );
        Self::record_decision("allow", true, reason, meta.started_at);
        LocalRateLimitDecision::Allow {
            degraded: true,
            prepaid_request_bytes: 0,
            bandwidth_enabled: snapshot.bandwidth_enabled(),
            quota: Some(quota),
        }
    }

    /// Local engine: plan (tenant) → optional API override → IP.
    /// API dimension only when an explicit `api_limits` rule matches (P2-4).
    fn check_qps_buckets(
        &self,
        input: &LocalRateLimitInput,
        snapshot: &TenantPolicySnapshot,
        meta: DecisionMeta,
        degraded: bool,
    ) -> Result<QuotaState, LocalRateLimitDecision> {
        let multiplier = self
            .commands
            .quota_multiplier(input.tenant_id)
            .max(0.1)
            .clamp(0.1, 10.0);
        let tenant_qps = Self::scaled(snapshot.tenant_qps, multiplier);
        let tenant_burst = Self::scaled(snapshot.tenant_burst, multiplier);
        let tenant_key = Self::bucket_key("tenant", input.tenant_id, "");
        let tenant_spec = Self::build_spec(tenant_burst, tenant_qps);
        let quota_of = |bucket: BucketQuota| QuotaState {
            limit: tenant_spec.capacity,
            window_secs: tenant_spec.capacity.div_ceil(tenant_qps.max(1)).max(1),
            remaining: bucket.remaining,
            reset_secs: bucket.reset_secs,
        };
        let quota = match self.check_bucket(tenant_key, tenant_spec, Instant::now()) {
            Ok(bucket) => quota_of(bucket),
            Err(retry_after_ms) => {
                let quota = quota_of(BucketQuota {
                    remaining: 0,
                    reset_secs: retry_after_ms.div_ceil(1000).max(1),
                });
                if Self::observe_only(snapshot) {
                    return Err(self.observe_allow(
                        input,
                        snapshot,
                        meta,
                        "tenant_qps_observe",
                        quota,
                    ));
                }
                return Err(self
                    .deny(input, meta, degraded, "tenant_qps", retry_after_ms)
                    .with_quota(quota));
            }
        };
        // Skip api dimension when encrypted envelope hides product_id or when no matching override.
        if input.product_id.is_some()
            && let Some(rule) = snapshot.api_rule(input.product_id.as_deref(), &input.api_endpoint)
        {
            let api_qps = Self::scaled(rule.effective_qps(snapshot.tenant_qps), multiplier);
            let api_burst = Self::scaled(rule.effective_burst(snapshot.tenant_burst), multiplier);
            let api_key = Self::bucket_key(
                "api",
                input.tenant_id,
                &format!(
                    "{}:{}",
                    input.product_id.as_deref().unwrap_or("default"),
                    input.api_endpoint
                ),
            );
            if let Err(retry_after_ms) = self.check_bucket(
                api_key,
                Self::build_spec(api_burst, api_qps),
                Instant::now(),
            ) {
                if Self::observe_only(snapshot) {
                    return Err(self.observe_allow(
                        input,
                        snapshot,
                        meta,
                        "api_qps_observe",
                        quota,
                    ));
                }
                return Err(self.deny(input, meta, degraded, "api_qps", retry_after_ms));
            }
        }
        let ip_key = Self::bucket_key("ip", input.tenant_id, &input.client_ip);
        if let Err(retry_after_ms) = self.check_bucket(
            ip_key,
            Self::build_spec(
                Self::scaled(snapshot.client_ip_burst, multiplier),
                Self::scaled(snapshot.client_ip_qps, multiplier),
            ),
            Instant::now(),
        ) {
            if Self::observe_only(snapshot) {
                return Err(self.observe_allow(
                    input,
                    snapshot,
                    meta,
                    "client_ip_qps_observe",
                    quota,
                ));
            }
            return Err(self.deny(input, meta, degraded, "client_ip_qps", retry_after_ms));
        }
        Ok(quota)
    }

    /// Bandwidth prepay of request bytes; returns prepaid bytes or the final decision.
    fn check_bandwidth(
        &self,
        input: &LocalRateLimitInput,
        snapshot: &TenantPolicySnapshot,
        meta: DecisionMeta,
        degraded: bool,
    ) -> Result<u64, LocalRateLimitDecision> {
        // amount > capacity can never pass — try_consume handles this.
        if !snapshot.bandwidth_enabled() || input.request_bytes == 0 {
            return Ok(0);
        }
        let spec = Self::bandwidth_spec(snapshot.bandwidth_bytes_per_sec().max(1));
        let bw_key = Self::bandwidth_bucket_key(input.tenant_id);
        let Err(retry_after_ms) =
            self.check_bucket_amount(bw_key, spec, input.request_bytes, Instant::now())
        else {
            return Ok(input.request_bytes);
        };
        let meta = DecisionMeta {
            bytes_in: i64::saturating_from(input.request_bytes),
            ..meta
        };
        if !Self::observe_only(snapshot) {
            return Err(self.deny(input, meta, degraded, "bandwidth", retry_after_ms.max(1)));
        }
        // Soft path: do not block; still surface metric/usage reason.
        self.push_usage(
            input,
            UsagePush {
                policy_version: meta.policy_version,
                snapshot_age_ms: meta.snapshot_age_ms,
                degraded: true,
                allowed: true,
                reason: Some("bandwidth_observe".to_string()),
                bytes_in: meta.bytes_in,
                bytes_out: 0,
            },
        );
        Self::record_decision("allow", true, "bandwidth_observe", meta.started_at);
        Err(LocalRateLimitDecision::Allow {
            degraded: true,
            prepaid_request_bytes: 0,
            bandwidth_enabled: true,
            quota: None,
        })
    }

    /// Stage-1 outer admission check: evaluates control commands, `tenant_qps`, `client_ip_qps`,
    /// ingress `bandwidth`, and (when `input.product_id.is_some()`, i.e. plaintext requests)
    /// `api_limits`, recording `allowed_count = 1`.
    #[must_use]
    pub fn check_outer_admission(&self, input: &LocalRateLimitInput) -> LocalRateLimitDecision {
        let snapshot = self.snapshots.get(input.tenant_id);
        let meta = DecisionMeta {
            policy_version: snapshot.version,
            // Touch policy id so snapshot correlation stays live across refresh cycles.
            snapshot_age_ms: snapshot.age_ms(),
            started_at: Instant::now(),
            bytes_in: 0,
        };
        let degraded = match self.check_policy_state(input, &snapshot, meta) {
            Ok(degraded) => degraded,
            Err(decision) => return decision,
        };
        let quota = match self.check_qps_buckets(input, &snapshot, meta, degraded) {
            Ok(quota) => quota,
            Err(decision) => return decision,
        };
        let prepaid_request_bytes = match self.check_bandwidth(input, &snapshot, meta, degraded) {
            Ok(bytes) => bytes,
            // 带宽观察模式放行：请求配额照常回写；带宽拒绝不带请求配额。
            Err(decision @ LocalRateLimitDecision::Allow { .. }) => {
                return decision.with_quota(quota);
            }
            Err(decision) => return decision,
        };
        // Only buffer degraded windows; normal allowed requests do not write to PG observation tables.
        if degraded {
            self.push_usage(
                input,
                UsagePush {
                    policy_version: meta.policy_version,
                    snapshot_age_ms: meta.snapshot_age_ms,
                    degraded,
                    allowed: true,
                    reason: None,
                    bytes_in: 0,
                    bytes_out: 0,
                },
            );
        }
        Self::record_decision("allow", degraded, "ok", meta.started_at);
        LocalRateLimitDecision::Allow {
            degraded,
            prepaid_request_bytes,
            bandwidth_enabled: snapshot.bandwidth_enabled(),
            quota: Some(quota),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn check(&self, input: &LocalRateLimitInput) -> LocalRateLimitDecision {
        self.check_outer_admission(input)
    }

    /// Stage-2 post-decrypt check exclusively for encrypted requests: evaluates ONLY `api_limits`
    /// sub-rules using the decrypted `(product_id, api_endpoint)` without touching `tenant_qps`,
    /// `client_ip_qps`, `bandwidth`, or double-counting `allowed_count`.
    /// Returns `Some(Deny)` when the sub-rule denies, or `None` when allowed.
    #[must_use]
    pub fn check_api_limit_only(
        &self,
        input: &LocalRateLimitInput,
    ) -> Option<LocalRateLimitDecision> {
        let snapshot = self.snapshots.get(input.tenant_id);
        if !snapshot.enabled || Self::observe_only(&snapshot) {
            return None;
        }
        let rule = snapshot.api_rule(input.product_id.as_deref(), &input.api_endpoint)?;
        let started_at = Instant::now();
        let degraded = self.is_snapshot_stale(&snapshot);
        let multiplier = self
            .commands
            .quota_multiplier(input.tenant_id)
            .max(0.1)
            .clamp(0.1, 10.0);
        let api_qps = Self::scaled(rule.effective_qps(snapshot.tenant_qps), multiplier);
        let api_burst = Self::scaled(rule.effective_burst(snapshot.tenant_burst), multiplier);
        let api_key = Self::bucket_key(
            "api",
            input.tenant_id,
            &format!(
                "{}:{}",
                input.product_id.as_deref().unwrap_or("default"),
                input.api_endpoint
            ),
        );
        match self.check_bucket(
            api_key,
            Self::build_spec(api_burst, api_qps),
            Instant::now(),
        ) {
            Ok(_) => None,
            Err(retry_after_ms) => {
                let snapshot_age_ms = snapshot.age_ms();
                // Do not increment allowed_count (already counted in Stage 1); record only the api_qps denial.
                self.usage_buffer.record(UsageDelta {
                    gateway_id: self.gateway_id.to_string(),
                    tenant_id: input.tenant_id.to_string(),
                    policy_version: snapshot.version,
                    product_id: input.product_id.as_deref().unwrap_or_default().to_string(),
                    api_endpoint: input.api_endpoint.clone(),
                    client_ip: Some(input.client_ip.clone()),
                    window_start_unix: chrono::Utc::now().timestamp(),
                    window_secs: 1,
                    allowed_count: 0,
                    denied_count: 1,
                    bytes_in: 0,
                    bytes_out: 0,
                    snapshot_age_ms: i64::saturating_from(snapshot_age_ms),
                    degraded,
                    degrade_reason: Some("api_qps".to_string()),
                });
                Self::record_decision("deny", degraded, "api_qps", started_at);
                Some(LocalRateLimitDecision::Deny {
                    retry_after_ms,
                    reason: "api_qps".to_string(),
                    quota: None,
                })
            }
        }
    }

    /// Post-response: settle bandwidth bucket (in+out shared) and emit bytes-only usage delta (U3).
    pub fn record_transfer(&self, rec: &TransferRecord) {
        if rec.bandwidth_enabled {
            let snapshot = self.snapshots.get(rec.tenant_id);
            // Prefer live snapshot rate; fall back to prepaid flag if policy vanished mid-request.
            let bytes_per_sec = if snapshot.bandwidth_enabled() {
                snapshot.bandwidth_bytes_per_sec().max(1)
            } else {
                1
            };
            let spec = Self::bandwidth_spec(bytes_per_sec);
            let extra_in = rec.bytes_in.saturating_sub(rec.prepaid_request_bytes);
            let debit = extra_in.saturating_add(rec.bytes_out);
            if debit > 0 {
                let key = Self::bandwidth_bucket_key(rec.tenant_id);
                let now = Instant::now();
                let cell = self.load_or_create_bucket(key, &spec.clone(), now);
                let mut guard = cell.lock();
                guard.refresh_if_needed(&spec, now);
                guard.consume_up_to(debit, now);
            }
        }
    }

    #[must_use]
    pub fn spawn_background_tasks(
        self: Arc<Self>,
        tarpc_pool: &TarpcClientPool,
        ratelimit_endpoint: &ServiceEndpoint,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        vec![
            refresher::spawn_snapshot_refresher(
                Arc::clone(&self),
                tarpc_pool.clone(),
                ratelimit_endpoint.clone(),
            ),
            refresher::spawn_usage_flusher(
                Arc::clone(&self),
                tarpc_pool.clone(),
                ratelimit_endpoint.clone(),
            ),
            refresher::spawn_command_poller(
                Arc::clone(&self),
                tarpc_pool.clone(),
                ratelimit_endpoint.clone(),
            ),
            refresher::spawn_bucket_janitor(Arc::clone(&self)),
        ]
    }

    pub async fn warm_start(
        self: Arc<Self>,
        tarpc_pool: &TarpcClientPool,
        ratelimit_endpoint: &ServiceEndpoint,
    ) {
        if let Err(error) =
            refresher::refresh_snapshots_once(self, tarpc_pool, ratelimit_endpoint).await
        {
            warn!(error = % error, "Gateway ratelimit warm start snapshot refresh failed");
        }
    }

    #[must_use]
    pub fn flush_usage_buffer(&self) -> Vec<UsageDeltaRecord> {
        self.usage_buffer.drain()
    }

    pub fn apply_usage_flush_result(ingested: usize) {
        LOCAL_RATELIMIT_USAGE_FLUSH_TOTAL
            .with_label_values(&["success"])
            .inc_by(ingested as u64);
    }

    #[must_use]
    pub fn prune_buckets(&self) -> usize {
        self.buckets.run_pending_tasks();
        let now = Instant::now();
        let keys = self
            .buckets
            .iter()
            .filter_map(|(key, cell)| {
                let guard = cell.lock();
                if now.duration_since(guard.last_seen) > self.bucket_idle_ttl {
                    Some((*key).clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for key in &keys {
            self.buckets.invalidate(key);
        }
        keys.len()
    }

    pub fn update_control_commands(&self, commands: &[mazbri_rpc::ratelimit::ControlCommand]) {
        // Count applied command types for observability (active set after server filter).
        let mut deny = 0u64;
        let mut quota = 0u64;
        let mut refresh = 0u64;
        for command in commands {
            match command.command_type.as_str() {
                "deny_until" => deny += 1,
                "quota_correction" => quota += 1,
                "refresh_policy" => refresh += 1,
                _ => {}
            }
        }
        self.commands.update_from_commands(commands);
        if deny > 0 {
            super::metrics::LOCAL_RATELIMIT_CONTROL_COMMANDS_APPLIED_TOTAL
                .with_label_values(&["deny_until"])
                .inc_by(deny);
        }
        if quota > 0 {
            super::metrics::LOCAL_RATELIMIT_CONTROL_COMMANDS_APPLIED_TOTAL
                .with_label_values(&["quota_correction"])
                .inc_by(quota);
        }
        if refresh > 0 {
            super::metrics::LOCAL_RATELIMIT_CONTROL_COMMANDS_APPLIED_TOTAL
                .with_label_values(&["refresh_policy"])
                .inc_by(refresh);
        }
    }

    /// Consume pending `refresh_policy` request (full snapshot refresh is fine).
    #[must_use]
    pub fn take_policy_refresh_request(&self) -> bool {
        self.commands.take_policy_refresh_request()
    }

    pub fn update_snapshot_age_metric(&self) {
        super::metrics::LOCAL_RATELIMIT_SNAPSHOT_AGE_SECONDS
            .set(self.snapshots.seconds_since_last_sync());
    }

    pub fn replace_snapshots(&self, snapshots: Vec<TenantPolicySnapshot>) {
        self.snapshots.replace_all(snapshots);
        self.update_snapshot_age_metric();
    }

    /// Test/helper: inject a single tenant snapshot into the store.
    #[cfg(test)]
    pub fn replace_snapshots_for_test(&self, snapshots: Vec<TenantPolicySnapshot>) {
        self.replace_snapshots(snapshots);
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::ApiLimitRule;
    use super::*;
    use std::collections::HashMap;

    fn engine() -> LocalRateLimitEngine {
        LocalRateLimitEngine::new("test-gw")
    }

    fn snapshot_with_bandwidth(tenant_id: Uuid, bandwidth_bps: i64) -> TenantPolicySnapshot {
        TenantPolicySnapshot {
            tenant_id,
            version: 1,
            enabled: true,
            enforcement_mode: EnforcementMode::LocalEnforced,
            stale_policy: StalePolicy::StaleAllow,
            max_snapshot_age_secs: 300,
            tenant_qps: 10_000,
            tenant_burst: 10_000,
            client_ip_qps: 10_000,
            client_ip_burst: 10_000,
            bandwidth_bps,
            api_limits: HashMap::new(),
            fetched_at: Instant::now(),
        }
    }

    fn input(tenant_id: Uuid, request_bytes: u64) -> LocalRateLimitInput {
        LocalRateLimitInput {
            tenant_id,
            product_id: Some("prod".into()),
            api_endpoint: "/api".into(),
            client_ip: "1.2.3.4".into(),
            request_bytes,
        }
    }

    #[test]
    fn bandwidth_zero_never_denies_on_bytes() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        eng.replace_snapshots_for_test(vec![snapshot_with_bandwidth(tenant, 0)]);
        // Huge body would exceed any small limit; with 0 bps must allow.
        match eng.check(&input(tenant, 50_000_000)) {
            LocalRateLimitDecision::Allow {
                bandwidth_enabled, ..
            } => assert!(!bandwidth_enabled),
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("unexpected deny: {reason}")
            }
        }
    }

    #[test]
    fn bandwidth_denies_when_request_exceeds_burst() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        // 1 Mbps => 125_000 byte/s, burst 1s => capacity 125_000
        eng.replace_snapshots_for_test(vec![snapshot_with_bandwidth(tenant, 1_000_000)]);
        match eng.check(&input(tenant, 200_000)) {
            LocalRateLimitDecision::Deny { reason, .. } => assert_eq!(reason, "bandwidth"),
            LocalRateLimitDecision::Allow { .. } => panic!("expected bandwidth deny"),
        }
    }

    #[test]
    fn bandwidth_allows_within_burst_and_prepaids() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        eng.replace_snapshots_for_test(vec![snapshot_with_bandwidth(tenant, 1_000_000)]);
        match eng.check(&input(tenant, 10_000)) {
            LocalRateLimitDecision::Allow {
                prepaid_request_bytes,
                bandwidth_enabled,
                ..
            } => {
                assert!(bandwidth_enabled);
                assert_eq!(prepaid_request_bytes, 10_000);
            }
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("unexpected deny: {reason}")
            }
        }
    }

    #[test]
    fn observe_only_bandwidth_allows() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        let mut snap = snapshot_with_bandwidth(tenant, 1_000_000);
        snap.enforcement_mode = EnforcementMode::ObserveOnly;
        eng.replace_snapshots_for_test(vec![snap]);
        match eng.check(&input(tenant, 200_000)) {
            LocalRateLimitDecision::Allow { degraded, .. } => assert!(degraded),
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("observe_only must not deny bandwidth: {reason}")
            }
        }
    }

    #[test]
    fn mbps_conversion_one_mbps() {
        let snap = snapshot_with_bandwidth(Uuid::nil(), 1_000_000);
        assert_eq!(snap.bandwidth_bytes_per_sec(), 125_000);
    }

    fn snapshot_plan(tenant_id: Uuid, tenant_qps: u64, tenant_burst: u64) -> TenantPolicySnapshot {
        TenantPolicySnapshot {
            tenant_id,
            version: 1,
            enabled: true,
            enforcement_mode: EnforcementMode::LocalEnforced,
            stale_policy: StalePolicy::StaleAllow,
            max_snapshot_age_secs: 300,
            tenant_qps,
            tenant_burst,
            client_ip_qps: tenant_qps,
            client_ip_burst: tenant_burst,
            bandwidth_bps: 0,
            api_limits: HashMap::new(),
            fetched_at: Instant::now(),
        }
    }

    /// P2-4: empty `api_limits` must not invent a second api bucket / `api_qps` reason.
    #[test]
    fn empty_api_limits_skips_api_dimension() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        // burst=1,qps=1 so second request is denied by plan, not api.
        eng.replace_snapshots_for_test(vec![snapshot_plan(tenant, 1, 1)]);
        assert!(matches!(
            eng.check(&input(tenant, 0)),
            LocalRateLimitDecision::Allow { .. }
        ));
        match eng.check(&input(tenant, 0)) {
            LocalRateLimitDecision::Deny { reason, .. } => {
                assert_eq!(
                    reason, "tenant_qps",
                    "must not be api_qps without overrides"
                );
            }
            LocalRateLimitDecision::Allow { .. } => panic!("expected tenant_qps deny"),
        }
    }

    /// N4：放行带租户配额（余量递减），租户 QPS 拒绝时余量为 0、`t` 至少 1 秒。
    #[test]
    fn tenant_quota_is_reported_for_ratelimit_headers() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        eng.replace_snapshots_for_test(vec![snapshot_plan(tenant, 1, 2)]);
        let first = eng.check(&input(tenant, 0)).quota();
        assert_eq!(
            first,
            Some(QuotaState {
                limit: 2,
                window_secs: 2,
                remaining: 1,
                reset_secs: 1
            })
        );
        assert_eq!(
            first.map(|q| q.policy_header()).as_deref(),
            Some("\"tenant\";q=2;w=2")
        );
        assert_eq!(
            first.map(|q| q.ratelimit_header()).as_deref(),
            Some("\"tenant\";r=1;t=1")
        );
        assert_eq!(
            eng.check(&input(tenant, 0)).quota().map(|q| q.remaining),
            Some(0)
        );
        let denied = eng.check(&input(tenant, 0));
        assert!(matches!(denied, LocalRateLimitDecision::Deny { .. }));
        let quota = denied.quota().expect("tenant_qps deny carries quota");
        assert_eq!(quota.remaining, 0);
        assert!(quota.reset_secs >= 1);
    }

    /// P2-4: explicit override still enforces `api_qps` when tighter than plan.
    #[test]
    fn matching_api_override_enforces_api_qps() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        let mut snap = snapshot_plan(tenant, 10_000, 10_000);
        snap.api_limits.insert(
            "/api".into(),
            ApiLimitRule {
                qps: Some(1),
                burst: Some(1),
            },
        );
        eng.replace_snapshots_for_test(vec![snap]);
        assert!(matches!(
            eng.check(&input(tenant, 0)),
            LocalRateLimitDecision::Allow { .. }
        ));
        match eng.check(&input(tenant, 0)) {
            LocalRateLimitDecision::Deny { reason, .. } => assert_eq!(reason, "api_qps"),
            LocalRateLimitDecision::Allow { .. } => panic!("expected api_qps deny"),
        }
    }

    #[test]
    fn quota_usage_ratio_rises_when_bucket_exhausts() {
        use super::super::metrics::GATEWAY_QUOTA_USAGE_RATIO;
        let eng = engine();
        let tenant = Uuid::new_v4();
        eng.replace_snapshots_for_test(vec![snapshot_plan(tenant, 2, 2)]);
        let req = input(tenant, 0);
        assert!(matches!(
            eng.check(&req),
            LocalRateLimitDecision::Allow { .. }
        ));
        assert!(matches!(
            eng.check(&req),
            LocalRateLimitDecision::Allow { .. }
        ));
        match eng.check(&req) {
            LocalRateLimitDecision::Deny { reason, .. } => assert_eq!(reason, "tenant_qps"),
            LocalRateLimitDecision::Allow { .. } => panic!("expected tenant_qps deny"),
        }
        let ratio = GATEWAY_QUOTA_USAGE_RATIO
            .with_label_values(&["tenant"])
            .get();
        assert!(
            ratio >= 0.99,
            "expected near-full tenant bucket usage, got {ratio}"
        );
    }

    #[test]
    fn encrypted_two_stage_check_does_not_double_deduct_tenant_qps() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        let mut snap = snapshot_plan(tenant, 10, 10);
        snap.api_limits.insert(
            "api:/v1/secret".into(),
            ApiLimitRule {
                qps: Some(5),
                burst: Some(5),
            },
        );
        eng.replace_snapshots_for_test(vec![snap]);

        let outer = LocalRateLimitInput {
            tenant_id: tenant,
            product_id: None,
            api_endpoint: "/api/v1/gateway".into(),
            client_ip: "10.0.0.8".into(),
            request_bytes: 256,
        };
        let inner = LocalRateLimitInput {
            tenant_id: tenant,
            product_id: Some("prod".into()),
            api_endpoint: "/v1/secret".into(),
            client_ip: "10.0.0.8".into(),
            request_bytes: 256,
        };

        // First 5 encrypted requests pass both Stage 1 (tenant burst=10) and Stage 2 (api burst=5).
        for idx in 1..=5 {
            match eng.check_outer_admission(&outer) {
                LocalRateLimitDecision::Allow { quota, .. } => {
                    assert_eq!(quota.map(|q| q.remaining), Some(10 - idx));
                }
                LocalRateLimitDecision::Deny { reason, .. } => {
                    panic!("request {idx} unexpectedly denied in stage 1: {reason}");
                }
            }
            assert!(
                eng.check_api_limit_only(&inner).is_none(),
                "request {idx} must pass stage 2 api_limits"
            );
        }

        // 6th encrypted request passes Stage 1 (remaining tenant tokens = 4, proving zero double deduction!)
        // and is accurately rejected in Stage 2 with reason == "api_qps".
        match eng.check_outer_admission(&outer) {
            LocalRateLimitDecision::Allow { quota, .. } => {
                assert_eq!(quota.map(|q| q.remaining), Some(4));
            }
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("6th request must not exhaust tenant_qps=10: {reason}");
            }
        }
        match eng.check_api_limit_only(&inner) {
            Some(LocalRateLimitDecision::Deny { reason, .. }) => {
                assert_eq!(reason, "api_qps");
            }
            other => panic!("expected stage 2 api_qps denial on 6th request, got {other:?}"),
        }

        let drained = eng.flush_usage_buffer();
        let total_allowed: i64 = drained.iter().map(|r| r.delta.allowed_count).sum();
        let total_denied: i64 = drained.iter().map(|r| r.delta.denied_count).sum();
        assert_eq!(
            total_allowed, 0,
            "normal allowed requests skip PG observation buffer"
        );
        assert_eq!(
            total_denied, 1,
            "stage 2 must record exactly the single api_qps denial"
        );
    }

    #[test]
    fn default_policy_with_fresh_sync_is_not_degraded_and_skips_usage_buffer() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        // Empty tenant policy set with fresh sync uses default_snapshot (tenant_id == nil).
        eng.replace_snapshots_for_test(Vec::new());
        match eng.check(&input(tenant, 0)) {
            LocalRateLimitDecision::Allow { degraded, .. } => {
                assert!(
                    !degraded,
                    "fresh default policy must not be marked degraded"
                );
            }
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("unexpected deny on default policy: {reason}");
            }
        }
        assert!(
            eng.flush_usage_buffer().is_empty(),
            "normal allowed request under healthy default policy must not flood rate_limit_events"
        );
    }

    #[test]
    fn observe_only_allows_qps_exhaustion_as_degraded_and_avoids_double_multiplier() {
        let eng = engine();
        let tenant = Uuid::new_v4();
        let mut api_limits = HashMap::new();
        // Rule omits explicit qps/burst so it falls back to snapshot.tenant_qps/tenant_burst.
        api_limits.insert(
            "/v1/pay".to_string(),
            ApiLimitRule {
                qps: None,
                burst: None,
            },
        );
        eng.replace_snapshots_for_test(vec![TenantPolicySnapshot {
            tenant_id: tenant,
            version: 1,
            enabled: true,
            enforcement_mode: EnforcementMode::ObserveOnly,
            stale_policy: StalePolicy::StaleAllow,
            max_snapshot_age_secs: 300,
            tenant_qps: 1,
            tenant_burst: 1,
            client_ip_qps: 1,
            client_ip_burst: 1,
            bandwidth_bps: 0,
            api_limits: api_limits.clone(),
            fetched_at: Instant::now(),
        }]);
        let inp = LocalRateLimitInput {
            tenant_id: tenant,
            product_id: Some("p1".into()),
            api_endpoint: "/v1/pay".to_string(),
            client_ip: "198.51.100.1".to_string(),
            request_bytes: 0,
        };
        assert!(matches!(
            eng.check(&inp),
            LocalRateLimitDecision::Allow { .. }
        ));
        // Second immediate call exhausts bucket=1, but ObserveOnly must Allow with degraded=true!
        match eng.check(&inp) {
            LocalRateLimitDecision::Allow { degraded, .. } => {
                assert!(
                    degraded,
                    "ObserveOnly bucket exhaustion must mark degraded=true"
                );
            }
            LocalRateLimitDecision::Deny { reason, .. } => {
                panic!("ObserveOnly must never return Deny: {reason}");
            }
        }

        // Verify single-scaling (not multiplier^2) when fallback api_rule uses tenant defaults.
        let tenant2 = Uuid::new_v4();
        let eng2 = engine();
        eng2.replace_snapshots_for_test(vec![TenantPolicySnapshot {
            tenant_id: tenant2,
            version: 1,
            enabled: true,
            enforcement_mode: EnforcementMode::LocalEnforced,
            stale_policy: StalePolicy::StaleAllow,
            max_snapshot_age_secs: 300,
            tenant_qps: 10,
            tenant_burst: 10,
            client_ip_qps: 100,
            client_ip_burst: 100,
            bandwidth_bps: 0,
            api_limits,
            fetched_at: Instant::now(),
        }]);
        eng2.update_control_commands(&[mazbri_rpc::ratelimit::ControlCommand {
            id: Uuid::now_v7().to_string(),
            tenant_id: tenant2.to_string(),
            policy_version: 1,
            command_type: "quota_correction".to_string(),
            command_payload: r#"{"quota_multiplier":0.5}"#.to_string(),
            effective_at_unix: chrono::Utc::now().timestamp() - 5,
            expires_at_unix: None,
            created_by: None,
            created_at_unix: chrono::Utc::now().timestamp() - 5,
            acknowledged_by: "{}".to_string(),
        }]);
        let inp2 = LocalRateLimitInput {
            tenant_id: tenant2,
            product_id: Some("p1".into()),
            api_endpoint: "/v1/pay".to_string(),
            client_ip: "198.51.100.2".to_string(),
            request_bytes: 0,
        };
        // 10 * 0.5 = 5 (NOT 10 * 0.5 * 0.5 = 2.5 -> 3!). First 5 must pass; 6th denies.
        for i in 0..5 {
            assert!(
                matches!(eng2.check(&inp2), LocalRateLimitDecision::Allow { .. }),
                "request {i} must pass under single-scaled burst=5"
            );
        }
        assert!(matches!(
            eng2.check(&inp2),
            LocalRateLimitDecision::Deny { .. }
        ));
    }
}
