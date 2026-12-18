//! 余额预检缓存：L1 本 Pod 原子槽位（分级 TTL + 软刷新 + 跌破阈值重插降档）
//! + L2 Redis（异步写回退避重试 + `25 ms` 低余额 / `250 ms` 充裕余额双队列微批 Pipeline `EVALSHA`）
//! + L3 billing 权威读（epoch/inflight 围栏 + 启动批量预热 + `bal_inv` 抖动预填）。

use dashmap::DashMap;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::{RedisClient, RedisScript};
use moka::sync::Cache;
use parking_lot::{Mutex, RwLock};
use rand::RngExt;
use rust_decimal::Decimal;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore, watch};
use tracing::{debug, warn};
use uuid::Uuid;

const MICRO_SCALE: u32 = 6;
const MICRO_FACTOR_I128: i128 = 1_000_000;
const L3_RECHECK_MIN_INTERVAL: Duration = Duration::from_secs(1);
const L3_SINGLEFLIGHT_HARD_TIMEOUT: Duration = Duration::from_secs(5);
const L2_SINGLEFLIGHT_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const L2_FLUSH_WINDOW: Duration = Duration::from_millis(25);
const L2_HIGH_TIER_FLUSH_WINDOW: Duration = Duration::from_millis(250);
const L2_FLUSH_ERROR_BACKOFF: Duration = Duration::from_millis(100);
const L2_FLUSH_BATCH_SIZE: usize = 64;
const HIGH_TIER_SOFT_REFRESH_CAP: Duration = Duration::from_secs(25);
const L2_SET_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(150),
    Duration::from_millis(400),
];
const WARMUP_L2_CONCURRENCY: usize = 16;
const BAL_INV_JITTER_MIN_MS: u64 = 10;
const BAL_INV_JITTER_MAX_MS: u64 = 60;

/// Atomically adjusts (`+refund` or `-debit`) an existing L2 Hash (`micros`, `l3_gen`) WITHOUT renewing its TTL.
/// Self-heals non-Hash legacy keys by deleting them and returning `false`.
/// When `current_l3_gen > slot_l3_gen`, real consumption (`delta < 0`) is still deducted from Redis's latest
/// authoritative value and returns `{new_micros, current_l3_gen}` to advance the local slot generation;
/// stale positive releases (`delta >= 0`) return `{cur_micros, current_l3_gen}` without over-crediting.
static ADJUST_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
if redis.call('EXISTS', KEYS[1]) == 0 then
    return false
end
if redis.call('TYPE', KEYS[1]).ok ~= 'hash' then
    redis.call('DEL', KEYS[1])
    return false
end
local cur_micros = tonumber(redis.call('HGET', KEYS[1], 'micros'))
local cur_gen = tonumber(redis.call('HGET', KEYS[1], 'l3_gen'))
if not cur_micros or not cur_gen then
    redis.call('DEL', KEYS[1])
    return false
end
local delta = tonumber(ARGV[1])
local slot_gen = tonumber(ARGV[2])
if cur_gen > slot_gen then
    if delta < 0 then
        local new_micros = redis.call('HINCRBY', KEYS[1], 'micros', delta)
        return {new_micros, cur_gen}
    end
    return {cur_micros, cur_gen}
end
local new_micros = redis.call('HINCRBY', KEYS[1], 'micros', delta)
return {new_micros, cur_gen}
",
    )
});

/// Self-healing Hash read for L2 balance `(micros, l3_gen)`.
static GET_BALANCE_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
if redis.call('EXISTS', KEYS[1]) == 0 then
    return false
end
if redis.call('TYPE', KEYS[1]).ok ~= 'hash' then
    redis.call('DEL', KEYS[1])
    return false
end
local m = tonumber(redis.call('HGET', KEYS[1], 'micros'))
local g = tonumber(redis.call('HGET', KEYS[1], 'l3_gen'))
if not m or not g then
    redis.call('DEL', KEYS[1])
    return false
end
return {m, g}
",
    )
});

/// Atomically writes authoritative L3 balance Hash (`micros`, monotonic `l3_gen`) with TTL.
static SET_BALANCE_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
if redis.call('EXISTS', KEYS[1]) == 1 and redis.call('TYPE', KEYS[1]).ok ~= 'hash' then
    redis.call('DEL', KEYS[1])
end
local prev_gen = tonumber(redis.call('HGET', KEYS[1], 'l3_gen') or '0') or 0
local req_gen = tonumber(ARGV[2]) or 1
local new_gen = prev_gen + 1
if req_gen > new_gen then
    new_gen = req_gen
end
redis.call('HSET', KEYS[1], 'micros', ARGV[1], 'l3_gen', new_gen)
redis.call('EXPIRE', KEYS[1], tonumber(ARGV[3]))
return new_gen
",
    )
});

/// Idempotent L2 backfill for background idle keepalive: writes Hash ONLY if key does not exist.
/// Returns `req_gen` on insert, or `0` when another replica already holds an active L2 key.
static SET_BALANCE_NX_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
if redis.call('EXISTS', KEYS[1]) == 1 then
    return 0
end
local req_gen = tonumber(ARGV[2]) or 1
redis.call('HSET', KEYS[1], 'micros', ARGV[1], 'l3_gen', req_gen)
redis.call('EXPIRE', KEYS[1], tonumber(ARGV[3]))
return req_gen
",
    )
});

/// Outcome of an atomic L1 balance compare-and-reserve attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1ReserveOutcome {
    Allowed { needs_soft_refresh: bool },
    Insufficient,
    Miss,
}

pub type L3BalanceFuture = Pin<Box<dyn Future<Output = Result<Decimal, String>> + Send>>;
type L3BalanceFetcherFn = Arc<dyn Fn(Uuid) -> L3BalanceFuture + Send + Sync>;

type L2GetFuture = Pin<Box<dyn Future<Output = anyhow::Result<Option<(i64, u64)>>> + Send>>;
type L2SetFuture = Pin<Box<dyn Future<Output = anyhow::Result<u64>> + Send>>;
type L2AdjustBatchFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<Vec<Option<(i64, u64)>>>> + Send>>;

trait L2BalanceBackend: Send + Sync {
    fn is_connected(&self) -> bool;
    fn get_balance(&self, key: String) -> L2GetFuture;
    fn set_balance(&self, key: String, micros: i64, local_gen: u64, ttl_secs: usize)
    -> L2SetFuture;
    fn set_balance_nx(
        &self,
        key: String,
        micros: i64,
        local_gen: u64,
        ttl_secs: usize,
    ) -> L2SetFuture;
    fn adjust_batch(&self, keys_and_args: Vec<(String, i64, u64)>) -> L2AdjustBatchFuture;
}

struct RedisL2Backend {
    redis: RedisClient,
}

impl L2BalanceBackend for RedisL2Backend {
    fn is_connected(&self) -> bool {
        self.redis.has_active_connections()
    }

    fn get_balance(&self, key: String) -> L2GetFuture {
        let redis = self.redis.clone();
        Box::pin(async move {
            redis
                .invoke_script_opt_i64_u64(&GET_BALANCE_LUA, std::slice::from_ref(&key), &[])
                .await
                .map_err(anyhow::Error::from)
        })
    }

    fn set_balance(
        &self,
        key: String,
        micros: i64,
        local_gen: u64,
        ttl_secs: usize,
    ) -> L2SetFuture {
        let redis = self.redis.clone();
        Box::pin(async move {
            let args = [
                micros.to_string(),
                local_gen.to_string(),
                ttl_secs.to_string(),
            ];
            redis
                .invoke_script_u64(&SET_BALANCE_LUA, std::slice::from_ref(&key), &args)
                .await
                .map_err(anyhow::Error::from)
        })
    }

    fn set_balance_nx(
        &self,
        key: String,
        micros: i64,
        local_gen: u64,
        ttl_secs: usize,
    ) -> L2SetFuture {
        let redis = self.redis.clone();
        Box::pin(async move {
            let args = [
                micros.to_string(),
                local_gen.to_string(),
                ttl_secs.to_string(),
            ];
            redis
                .invoke_script_u64(&SET_BALANCE_NX_LUA, std::slice::from_ref(&key), &args)
                .await
                .map_err(anyhow::Error::from)
        })
    }

    fn adjust_batch(&self, keys_and_args: Vec<(String, i64, u64)>) -> L2AdjustBatchFuture {
        let redis = self.redis.clone();
        Box::pin(async move {
            redis
                .invoke_script_batch_opt_i64_u64(&ADJUST_LUA, &keys_and_args)
                .await
                .map_err(anyhow::Error::from)
        })
    }
}

#[derive(Debug)]
struct L1BalanceSlot {
    micros: AtomicI64,
    last_l2_micros: AtomicI64,
    l3_gen: AtomicU64,
    epoch: u64,
    fetched_at: Instant,
    l2_synced: AtomicBool,
    high_tier: AtomicBool,
}

struct BalanceL1Expiry {
    low_ttl: Duration,
    high_ttl: Duration,
}

impl moka::Expiry<Uuid, Arc<L1BalanceSlot>> for BalanceL1Expiry {
    fn expire_after_create(
        &self,
        _key: &Uuid,
        value: &Arc<L1BalanceSlot>,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(if value.high_tier.load(Ordering::Acquire) {
            self.high_ttl
        } else {
            self.low_ttl
        })
    }

    fn expire_after_update(
        &self,
        _key: &Uuid,
        value: &Arc<L1BalanceSlot>,
        _updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(if value.high_tier.load(Ordering::Acquire) {
            self.high_ttl
        } else {
            self.low_ttl
        })
    }
}

#[derive(Clone)]
struct InflightL3Slot {
    slot_id: u64,
    rx: watch::Receiver<Option<Result<Decimal, String>>>,
}

#[derive(Debug, Default)]
struct PendingTenantDelta {
    delta: AtomicI64,
    queued_low: AtomicBool,
    queued_high: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
struct FlushedDeltaEntry {
    tenant_id: Uuid,
    delta: i64,
    epoch: Option<u64>,
    l3_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    FlushedOk,
    FlushedWithError,
    DeferredOnly,
    Idle,
}

#[derive(Debug, Clone, Copy)]
struct PendingL2Sync {
    tenant_id: Uuid,
    l3_micros: i64,
    local_gen: u64,
    l2_ttl_secs: usize,
    installed_epoch: u64,
}

struct BalanceCacheInner {
    l1: Cache<Uuid, Arc<L1BalanceSlot>>,
    last_l3_fetch: Cache<Uuid, Instant>,
    l2_inflight: DashMap<Uuid, watch::Receiver<Option<bool>>>,
    l3_inflight: DashMap<Uuid, InflightL3Slot>,
    next_l3_slot_id: AtomicU64,
    pending_l2_deltas: DashMap<Uuid, PendingTenantDelta>,
    low_dirty_queue: Mutex<Vec<Uuid>>,
    high_dirty_queue: Mutex<Vec<Uuid>>,
    tenant_epochs: DashMap<Uuid, u64>,
    next_epoch: AtomicU64,
    next_l3_gen: AtomicU64,
    global_min_epoch: AtomicU64,
    install_lock: Mutex<()>,
    low_wake_notify: Notify,
    high_wake_notify: Notify,
    low_urgent_notify: Notify,
    high_urgent_notify: Notify,
    demote_urgent_notify: Notify,
    l2_sync_done_notify: Notify,
    redis: RedisClient,
    l2: Arc<dyn L2BalanceBackend>,
    l3_fetcher: RwLock<Option<L3BalanceFetcherFn>>,
    l1_ttl: Duration,
    l2_ttl_secs: usize,
    high_balance_threshold_micros: i64,
    high_balance_l1_ttl: Duration,
    high_balance_l2_ttl_secs: usize,
    l2_set_retry_backoffs: [Duration; 3],
    bal_inv_jitter_ms: (u64, u64),
    enabled: bool,
}

#[derive(Debug, Clone)]
pub struct BalanceCacheConfig {
    pub enabled: bool,
    /// 低余额档 L1 内存 TTL
    pub l1_ttl: Duration,
    /// 低余额档 L2 Redis TTL（秒，Redis SET EX 最小 1，默认 10s）
    pub l2_ttl_secs: u64,
    /// 充裕余额判定阈值（元）
    pub high_balance_threshold: Decimal,
    /// 充裕余额档 L1 内存 TTL（默认 120s）
    pub high_balance_l1_ttl: Duration,
    /// 充裕余额档 L2 Redis TTL（秒，默认 600s）
    pub high_balance_l2_ttl_secs: u64,
    pub l1_max_capacity: u64,
}

impl Default for BalanceCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            l1_ttl: Duration::from_millis(5000),
            l2_ttl_secs: 10,
            high_balance_threshold: Decimal::from(500),
            high_balance_l1_ttl: Duration::from_secs(120),
            high_balance_l2_ttl_secs: 600,
            l1_max_capacity: 50_000,
        }
    }
}

/// Epoch fence captured before querying PG for background idle keepalive.
#[derive(Debug, Clone)]
pub struct IdleRefreshFence {
    global_min_epoch: u64,
    tenant_epochs: std::collections::HashMap<Uuid, u64>,
}

impl IdleRefreshFence {
    fn tenant_epoch(&self, tenant_id: Uuid) -> Option<u64> {
        self.tenant_epochs.get(&tenant_id).copied()
    }
}

/// Summary counters returned by a background idle keepalive round.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IdleRefreshStats {
    pub filled_from_l2: usize,
    pub installed_from_l3: usize,
    pub skipped_hot_or_pending: usize,
    pub skipped_fenced: usize,
    pub skipped_low_tier: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedL1Fingerprint {
    Any,
    MustMatch(Option<(u64, i64)>),
}

enum IdleL2RefreshOutcome {
    FilledFromL2,
    Miss(Option<(u64, i64)>),
    HotOrPending,
    Fenced,
    LowTier,
    Error,
}

#[derive(Clone)]
pub struct BalancePrecheckCache {
    inner: Arc<BalanceCacheInner>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceCacheSource {
    L1,
    L2,
}

#[must_use]
pub fn decimal_to_micros(value: Decimal) -> i64 {
    let scaled = (value * Decimal::from(MICRO_FACTOR_I128)).round();
    let mantissa = scaled.trunc().mantissa();
    i64::try_from(mantissa).unwrap_or_else(|_| {
        if mantissa.is_negative() {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

#[must_use]
pub fn micros_to_decimal(micros: i64) -> Decimal {
    Decimal::new(micros, MICRO_SCALE)
}

impl BalanceCacheInner {
    fn soft_refresh_after(&self, high_tier: bool) -> Duration {
        if high_tier {
            let seventy_pct_ms =
                u64::saturating_from(self.high_balance_l1_ttl.as_millis()).saturating_mul(7) / 10;
            Duration::from_millis(seventy_pct_ms).min(HIGH_TIER_SOFT_REFRESH_CAP)
        } else {
            let seventy_pct_ms =
                u64::saturating_from(self.l1_ttl.as_millis()).saturating_mul(7) / 10;
            Duration::from_millis(seventy_pct_ms)
        }
    }

    fn allocate_tenant_epoch(&self, tenant_id: Uuid) -> u64 {
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.tenant_epochs.insert(tenant_id, epoch);
        epoch
    }

    fn allocate_l3_gen(&self) -> u64 {
        let now_us = u64::try_from(chrono::Utc::now().timestamp_micros()).unwrap_or(1);
        let prev = self.next_l3_gen.fetch_max(now_us, Ordering::AcqRel);
        if prev >= now_us {
            self.next_l3_gen.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            now_us
        }
    }

    fn current_tenant_epoch(&self, tenant_id: Uuid) -> Option<u64> {
        self.l1
            .get(&tenant_id)
            .map(|slot| slot.epoch)
            .or_else(|| self.tenant_epochs.get(&tenant_id).map(|e| *e))
    }

    fn exact_recorded_tenant_epoch(&self, tenant_id: Uuid) -> Option<u64> {
        self.tenant_epochs.get(&tenant_id).map(|e| *e)
    }

    fn is_exact_tenant_epoch(&self, tenant_id: Uuid, expected_epoch: u64) -> bool {
        expected_epoch >= self.global_min_epoch.load(Ordering::Acquire)
            && self
                .tenant_epochs
                .get(&tenant_id)
                .is_some_and(|cur| *cur == expected_epoch)
    }

    fn current_tenant_l3_gen(&self, tenant_id: Uuid) -> u64 {
        self.l1
            .get(&tenant_id)
            .map_or(0, |slot| slot.l3_gen.load(Ordering::Acquire))
    }

    fn is_epoch_current(&self, tenant_id: Uuid, batch_epoch: Option<u64>) -> bool {
        let min_epoch = self.global_min_epoch.load(Ordering::Acquire);
        match batch_epoch {
            Some(ep) => {
                ep >= min_epoch
                    && self
                        .tenant_epochs
                        .get(&tenant_id)
                        .is_none_or(|cur| *cur == ep)
            }
            None => self
                .tenant_epochs
                .get(&tenant_id)
                .is_none_or(|cur| *cur < min_epoch),
        }
    }

    fn redis_key(&self, tenant_id: Uuid) -> String {
        self.redis.billing_balance_key(tenant_id)
    }

    fn pending_delta(&self, tenant_id: Uuid) -> i64 {
        self.pending_l2_deltas
            .get(&tenant_id)
            .map_or(0, |entry| entry.delta.load(Ordering::Acquire))
    }

    fn record_delta(&self, tenant_id: Uuid, delta_micros: i64) {
        if delta_micros == 0 {
            return;
        }
        let is_high = if let Some(slot) = self.l1.get(&tenant_id) {
            let prev = slot.micros.fetch_add(delta_micros, Ordering::AcqRel);
            let after = prev.saturating_add(delta_micros);
            slot.high_tier.load(Ordering::Acquire) && after >= self.high_balance_threshold_micros
        } else {
            false
        };
        self.record_l2_delta_with_tier(tenant_id, delta_micros, is_high);
    }

    fn is_tenant_high_tier(&self, tenant_id: Uuid) -> bool {
        self.l1
            .get(&tenant_id)
            .is_some_and(|slot| slot.high_tier.load(Ordering::Acquire))
    }

    fn enqueue_dirty_tenant(&self, tenant_id: Uuid, high_tier: bool) {
        if high_tier {
            let queue_len = {
                let mut q = self.high_dirty_queue.lock();
                q.push(tenant_id);
                q.len()
            };
            if queue_len >= L2_FLUSH_BATCH_SIZE {
                self.high_urgent_notify.notify_one();
            } else {
                self.high_wake_notify.notify_one();
            }
        } else {
            let queue_len = {
                let mut q = self.low_dirty_queue.lock();
                q.push(tenant_id);
                q.len()
            };
            if queue_len >= L2_FLUSH_BATCH_SIZE {
                self.low_urgent_notify.notify_one();
            } else {
                self.low_wake_notify.notify_one();
            }
        }
    }

    fn ensure_queued_low(&self, tenant_id: Uuid) {
        let should_push = self.pending_l2_deltas.get(&tenant_id).is_some_and(|entry| {
            entry.delta.load(Ordering::SeqCst) != 0
                && !entry.queued_low.swap(true, Ordering::SeqCst)
        });
        if should_push {
            self.low_dirty_queue.lock().push(tenant_id);
        }
    }

    fn record_l2_delta_with_tier(&self, tenant_id: Uuid, delta_micros: i64, high_tier: bool) {
        if delta_micros == 0 {
            return;
        }
        let became_queued = if let Some(entry) = self.pending_l2_deltas.get(&tenant_id) {
            let prev = entry.delta.fetch_add(delta_micros, Ordering::SeqCst);
            let queued = if high_tier {
                &entry.queued_high
            } else {
                &entry.queued_low
            };
            prev.saturating_add(delta_micros) != 0 && !queued.swap(true, Ordering::SeqCst)
        } else {
            let entry = self.pending_l2_deltas.entry(tenant_id).or_default();
            let prev = entry.delta.fetch_add(delta_micros, Ordering::SeqCst);
            let queued = if high_tier {
                &entry.queued_high
            } else {
                &entry.queued_low
            };
            prev.saturating_add(delta_micros) != 0 && !queued.swap(true, Ordering::SeqCst)
        };
        if became_queued {
            self.enqueue_dirty_tenant(tenant_id, high_tier);
        }
    }

    fn requeue_failed_batch(&self, batch: &[FlushedDeltaEntry]) {
        let mut requeued_low = Vec::new();
        let mut requeued_high = Vec::new();
        for item in batch {
            if item.delta == 0 || !self.is_epoch_current(item.tenant_id, item.epoch) {
                continue;
            }
            let high_tier = self.is_tenant_high_tier(item.tenant_id);
            let became_queued = {
                let entry = self.pending_l2_deltas.entry(item.tenant_id).or_default();
                let prev = entry.delta.fetch_add(item.delta, Ordering::SeqCst);
                let queued = if high_tier {
                    &entry.queued_high
                } else {
                    &entry.queued_low
                };
                prev.saturating_add(item.delta) != 0 && !queued.swap(true, Ordering::SeqCst)
            };
            if became_queued {
                if high_tier {
                    requeued_high.push(item.tenant_id);
                } else {
                    requeued_low.push(item.tenant_id);
                }
            }
        }
        if !requeued_low.is_empty() {
            self.low_dirty_queue.lock().extend(requeued_low);
        }
        if !requeued_high.is_empty() {
            self.high_dirty_queue.lock().extend(requeued_high);
        }
    }

    /// Drains ready dirty tenants for one tier into Redis pipeline batches.
    ///
    /// Tenants whose active L1 slot still has `l2_synced == false` (async `SET_BALANCE_LUA`
    /// in flight) keep their pending delta and `queued_*` flag untouched and are returned to
    /// the tier's dirty queue so `ADJUST_LUA` never races ahead of `SET_BALANCE_LUA`.
    fn drain_dirty_batches_for_tier(
        &self,
        high_tier: bool,
    ) -> (Vec<Vec<FlushedDeltaEntry>>, usize) {
        let queue_mutex = if high_tier {
            &self.high_dirty_queue
        } else {
            &self.low_dirty_queue
        };
        let dirty_ids = {
            let mut q = queue_mutex.lock();
            if q.is_empty() {
                return (Vec::new(), 0);
            }
            std::mem::take(&mut *q)
        };
        let mut collected = Vec::with_capacity(dirty_ids.len());
        let mut deferred = Vec::new();
        for tenant_id in dirty_ids {
            if let Some(slot) = self.l1.get(&tenant_id)
                && !slot.l2_synced.load(Ordering::Acquire)
            {
                deferred.push(tenant_id);
                continue;
            }
            let Some(entry) = self.pending_l2_deltas.get(&tenant_id) else {
                continue;
            };
            if high_tier {
                entry.queued_high.store(false, Ordering::SeqCst);
            } else {
                entry.queued_low.store(false, Ordering::SeqCst);
            }
            let delta = entry.delta.swap(0, Ordering::SeqCst);
            if delta == 0 {
                continue;
            }
            let epoch = self.current_tenant_epoch(tenant_id);
            let l3_gen = self.current_tenant_l3_gen(tenant_id);
            collected.push(FlushedDeltaEntry {
                tenant_id,
                delta,
                epoch,
                l3_gen,
            });
        }
        let deferred_count = deferred.len();
        if !deferred.is_empty() {
            queue_mutex.lock().extend(deferred);
        }
        let batches = collected
            .chunks(L2_FLUSH_BATCH_SIZE)
            .map(<[FlushedDeltaEntry]>::to_vec)
            .collect();
        (batches, deferred_count)
    }

    fn drain_dirty_batches(&self) -> (Vec<Vec<FlushedDeltaEntry>>, usize) {
        let (mut low_batches, low_def) = self.drain_dirty_batches_for_tier(false);
        let (high_batches, high_def) = self.drain_dirty_batches_for_tier(true);
        low_batches.extend(high_batches);
        (low_batches, low_def + high_def)
    }

    fn apply_l2_batch_results(
        &self,
        batch: &[FlushedDeltaEntry],
        results: Vec<Option<(i64, u64)>>,
    ) {
        for (item, maybe_l2) in batch.iter().zip(results) {
            if !self.is_epoch_current(item.tenant_id, item.epoch) {
                continue;
            }
            match maybe_l2 {
                Some((new_l2_micros, current_l3_gen)) => {
                    if let Some(slot) = self.l1.get(&item.tenant_id)
                        && Some(slot.epoch) == item.epoch
                    {
                        slot.l3_gen.fetch_max(current_l3_gen, Ordering::AcqRel);
                        let prev_l2 = slot.last_l2_micros.swap(new_l2_micros, Ordering::AcqRel);
                        let expected_l2 = prev_l2.saturating_add(item.delta);
                        let external_drift = new_l2_micros.saturating_sub(expected_l2);
                        if external_drift != 0 {
                            slot.micros.fetch_add(external_drift, Ordering::AcqRel);
                        }
                    }
                }
                None => {
                    // L2 key expired or self-healed; evict L1 slot at the same epoch so L3 refresh holds.
                    if let Some(slot) = self.l1.get(&item.tenant_id)
                        && Some(slot.epoch) == item.epoch
                    {
                        self.l1.invalidate(&item.tenant_id);
                    }
                }
            }
        }
    }

    async fn flush_batches_to_redis(
        &self,
        batches: Vec<Vec<FlushedDeltaEntry>>,
        deferred_count: usize,
    ) -> FlushOutcome {
        if batches.is_empty() {
            return if deferred_count > 0 {
                FlushOutcome::DeferredOnly
            } else {
                FlushOutcome::Idle
            };
        }
        let mut had_error = false;
        for batch in batches {
            let keys_and_args: Vec<(String, i64, u64)> = batch
                .iter()
                .map(|item| (self.redis_key(item.tenant_id), item.delta, item.l3_gen))
                .collect();
            match self.l2.adjust_batch(keys_and_args).await {
                Ok(results) => self.apply_l2_batch_results(&batch, results),
                Err(error) => {
                    had_error = true;
                    warn!(
                        batch_len = batch.len(),
                        error = %error,
                        "balance precheck redis batch evalsha failed; requeuing current-epoch deltas"
                    );
                    self.requeue_failed_batch(&batch);
                }
            }
        }
        if had_error {
            FlushOutcome::FlushedWithError
        } else {
            FlushOutcome::FlushedOk
        }
    }

    async fn flush_tier_pending_to_redis(&self, high_tier: bool) -> FlushOutcome {
        if !self.l2.is_connected() {
            return FlushOutcome::Idle;
        }
        let (batches, deferred_count) = self.drain_dirty_batches_for_tier(high_tier);
        self.flush_batches_to_redis(batches, deferred_count).await
    }

    async fn flush_all_pending_to_redis(&self) -> FlushOutcome {
        if !self.l2.is_connected() {
            return FlushOutcome::Idle;
        }
        let (batches, deferred_count) = self.drain_dirty_batches();
        self.flush_batches_to_redis(batches, deferred_count).await
    }

    fn install_l3_slot_inner(&self, tenant_id: Uuid, l3_micros: i64) -> Option<PendingL2Sync> {
        let pending = self.pending_delta(tenant_id);
        let effective_micros = l3_micros.saturating_add(pending);
        let is_high = effective_micros >= self.high_balance_threshold_micros;
        let effective_l2_ttl_secs = if is_high {
            self.high_balance_l2_ttl_secs
        } else {
            self.l2_ttl_secs
        };
        let installed_epoch = self.allocate_tenant_epoch(tenant_id);
        let local_gen = self.allocate_l3_gen();
        let l2_connected = self.l2.is_connected();
        let slot = Arc::new(L1BalanceSlot {
            micros: AtomicI64::new(effective_micros),
            last_l2_micros: AtomicI64::new(l3_micros),
            l3_gen: AtomicU64::new(local_gen),
            epoch: installed_epoch,
            fetched_at: Instant::now(),
            l2_synced: AtomicBool::new(!l2_connected),
            high_tier: AtomicBool::new(is_high),
        });
        self.l1.insert(tenant_id, slot);
        self.last_l3_fetch.insert(tenant_id, Instant::now());
        l2_connected.then_some(PendingL2Sync {
            tenant_id,
            l3_micros,
            local_gen,
            l2_ttl_secs: effective_l2_ttl_secs,
            installed_epoch,
        })
    }

    async fn sync_l2_balance_with_retry(self: Arc<Self>, sync: PendingL2Sync) {
        let key = self.redis_key(sync.tenant_id);
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..=self.l2_set_retry_backoffs.len() {
            if !self.is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch) {
                return;
            }
            match self
                .l2
                .set_balance(
                    key.clone(),
                    sync.l3_micros,
                    sync.local_gen,
                    sync.l2_ttl_secs,
                )
                .await
            {
                Ok(redis_gen) => {
                    if !self.is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch) {
                        return;
                    }
                    if let Some(slot) = self.l1.get(&sync.tenant_id)
                        && slot.epoch == sync.installed_epoch
                    {
                        slot.l3_gen
                            .fetch_max(redis_gen.max(sync.local_gen), Ordering::AcqRel);
                        slot.l2_synced.store(true, Ordering::Release);
                        if self.pending_delta(sync.tenant_id) != 0 {
                            self.l2_sync_done_notify.notify_one();
                        }
                    }
                    return;
                }
                Err(error) => {
                    last_error = Some(error);
                    if let Some(&backoff) = self.l2_set_retry_backoffs.get(attempt) {
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        }
        if self.is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch) {
            if let Some(slot) = self.l1.get(&sync.tenant_id)
                && slot.epoch == sync.installed_epoch
            {
                self.l1.invalidate(&sync.tenant_id);
            }
            warn!(
                tenant_id = %sync.tenant_id,
                error = ?last_error,
                "balance precheck async Redis SET failed after retries; evicted L1 slot"
            );
            self.l2_sync_done_notify.notify_one();
        }
    }

    fn spawn_async_l2_sync(self: &Arc<Self>, sync: PendingL2Sync) {
        if tokio::runtime::Handle::try_current().is_ok() {
            let inner = Arc::clone(self);
            tokio::spawn(inner.sync_l2_balance_with_retry(sync));
        }
    }
}

impl BalancePrecheckCache {
    #[must_use]
    pub fn new(redis: RedisClient, config: &BalanceCacheConfig) -> Self {
        let l2: Arc<dyn L2BalanceBackend> = Arc::new(RedisL2Backend {
            redis: redis.clone(),
        });
        Self::with_backend(
            redis,
            l2,
            config,
            L2_SET_RETRY_BACKOFFS,
            (BAL_INV_JITTER_MIN_MS, BAL_INV_JITTER_MAX_MS),
        )
    }

    fn with_backend(
        redis: RedisClient,
        l2: Arc<dyn L2BalanceBackend>,
        config: &BalanceCacheConfig,
        l2_set_retry_backoffs: [Duration; 3],
        bal_inv_jitter_ms: (u64, u64),
    ) -> Self {
        let low_ttl = config.l1_ttl.max(Duration::from_millis(1));
        let high_ttl = config.high_balance_l1_ttl.max(low_ttl);
        let l1 = Cache::builder()
            .max_capacity(config.l1_max_capacity)
            .expire_after(BalanceL1Expiry { low_ttl, high_ttl })
            .build();
        let last_l3_fetch = Cache::builder()
            .max_capacity(config.l1_max_capacity)
            .time_to_idle(Duration::from_secs(600))
            .build();
        let l2_ttl_secs = usize::saturating_from(config.l2_ttl_secs.max(1));
        let high_balance_l2_ttl_secs = usize::saturating_from(
            config
                .high_balance_l2_ttl_secs
                .max(config.l2_ttl_secs.max(1)),
        );
        let high_balance_threshold_micros =
            decimal_to_micros(config.high_balance_threshold.max(Decimal::ZERO));
        let inner = Arc::new(BalanceCacheInner {
            l1,
            last_l3_fetch,
            l2_inflight: DashMap::new(),
            l3_inflight: DashMap::new(),
            next_l3_slot_id: AtomicU64::new(1),
            pending_l2_deltas: DashMap::new(),
            low_dirty_queue: Mutex::new(Vec::new()),
            high_dirty_queue: Mutex::new(Vec::new()),
            tenant_epochs: DashMap::new(),
            next_epoch: AtomicU64::new(1),
            next_l3_gen: AtomicU64::new(1),
            global_min_epoch: AtomicU64::new(0),
            install_lock: Mutex::new(()),
            low_wake_notify: Notify::new(),
            high_wake_notify: Notify::new(),
            low_urgent_notify: Notify::new(),
            high_urgent_notify: Notify::new(),
            demote_urgent_notify: Notify::new(),
            l2_sync_done_notify: Notify::new(),
            redis,
            l2,
            l3_fetcher: RwLock::new(None),
            l1_ttl: low_ttl,
            l2_ttl_secs,
            high_balance_threshold_micros,
            high_balance_l1_ttl: high_ttl,
            high_balance_l2_ttl_secs,
            l2_set_retry_backoffs,
            bal_inv_jitter_ms,
            enabled: config.enabled,
        });
        let cache = Self { inner };
        if cache.inner.enabled && tokio::runtime::Handle::try_current().is_ok() {
            cache.spawn_invalidation_subscriber();
            cache.spawn_l2_flush_worker();
        }
        cache
    }

    /// Injects the authoritative L3 balance fetcher (typically `BillingService::get_balance`)
    /// driving L1 soft refresh, insufficient-balance background recheck, and `bal_inv` prefill.
    #[must_use]
    pub fn with_l3_fetcher<F, Fut>(self, fetcher: F) -> Self
    where
        F: Fn(Uuid) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        let wrapped: L3BalanceFetcherFn = Arc::new(move |tenant_id| Box::pin(fetcher(tenant_id)));
        *self.inner.l3_fetcher.write() = Some(wrapped);
        self
    }

    fn spawn_invalidation_subscriber(&self) {
        let channel = self.inner.redis.billing_balance_invalidation_channel();
        let this = self.clone();
        drop(self.inner.redis.spawn_pubsub_listener(
            channel,
            "gateway-balance-inv",
            move |payload: String| {
                this.apply_invalidation_payload(&payload);
            },
        ));
    }

    fn spawn_l2_flush_worker(&self) {
        if !self.inner.l2.is_connected() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut last_low_flush: Option<Instant> = None;
            let mut last_high_flush: Option<Instant> = None;
            let mut urgent_low = false;
            let mut urgent_high = false;
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let low_len = inner.low_dirty_queue.lock().len();
                let high_len = inner.high_dirty_queue.lock().len();
                let low_ready = low_len > 0
                    && (urgent_low
                        || low_len >= L2_FLUSH_BATCH_SIZE
                        || last_low_flush.is_none_or(|t| t.elapsed() >= L2_FLUSH_WINDOW));
                let high_ready = high_len > 0
                    && (urgent_high
                        || high_len >= L2_FLUSH_BATCH_SIZE
                        || last_high_flush
                            .is_none_or(|t| t.elapsed() >= L2_HIGH_TIER_FLUSH_WINDOW));

                if low_ready || high_ready {
                    let mut had_error = false;
                    let mut any_deferred = false;
                    let mut any_flushed = false;
                    if low_ready {
                        urgent_low = false;
                        match inner.flush_tier_pending_to_redis(false).await {
                            FlushOutcome::FlushedOk => {
                                last_low_flush = Some(Instant::now());
                                any_flushed = true;
                            }
                            FlushOutcome::FlushedWithError => {
                                last_low_flush = Some(Instant::now());
                                had_error = true;
                            }
                            FlushOutcome::DeferredOnly => {
                                any_deferred = true;
                            }
                            FlushOutcome::Idle => {}
                        }
                    }
                    if high_ready {
                        urgent_high = false;
                        match inner.flush_tier_pending_to_redis(true).await {
                            FlushOutcome::FlushedOk => {
                                last_high_flush = Some(Instant::now());
                                any_flushed = true;
                            }
                            FlushOutcome::FlushedWithError => {
                                last_high_flush = Some(Instant::now());
                                had_error = true;
                            }
                            FlushOutcome::DeferredOnly => {
                                any_deferred = true;
                            }
                            FlushOutcome::Idle => {}
                        }
                    }
                    if had_error {
                        tokio::time::sleep(L2_FLUSH_ERROR_BACKOFF).await;
                    } else if any_deferred && !any_flushed {
                        tokio::select! {
                            () = tokio::time::sleep(L2_FLUSH_WINDOW) => {}
                            () = inner.l2_sync_done_notify.notified() => {}
                            () = inner.demote_urgent_notify.notified() => { urgent_low = true; }
                            () = inner.low_urgent_notify.notified() => { urgent_low = true; }
                            () = inner.high_urgent_notify.notified() => { urgent_high = true; }
                        }
                    }
                    continue;
                }

                let low_deadline = (low_len > 0)
                    .then(|| last_low_flush.map(|t| t + L2_FLUSH_WINDOW))
                    .flatten();
                let high_deadline = (high_len > 0)
                    .then(|| last_high_flush.map(|t| t + L2_HIGH_TIER_FLUSH_WINDOW))
                    .flatten();
                let next_deadline = match (low_deadline, high_deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let sleep_dur = next_deadline.map_or(Duration::ZERO, |dl| {
                    dl.saturating_duration_since(Instant::now())
                });
                tokio::select! {
                    () = tokio::time::sleep(sleep_dur), if next_deadline.is_some() => {}
                    () = inner.low_wake_notify.notified(), if low_len == 0 => {}
                    () = inner.high_wake_notify.notified(), if high_len == 0 => {}
                    () = inner.l2_sync_done_notify.notified(), if low_len > 0 || high_len > 0 => {}
                    () = inner.demote_urgent_notify.notified() => { urgent_low = true; }
                    () = inner.low_urgent_notify.notified() => { urgent_low = true; }
                    () = inner.high_urgent_notify.notified() => { urgent_high = true; }
                }
            }
        });
    }

    /// Flushes all pending low- and high-tier L2 deltas during graceful shutdown within `timeout`.
    pub async fn flush_on_shutdown(&self, timeout: Duration) {
        if !self.inner.enabled || !self.inner.l2.is_connected() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let _ = tokio::time::timeout(timeout, async move {
            loop {
                match inner.flush_all_pending_to_redis().await {
                    FlushOutcome::FlushedOk | FlushOutcome::Idle => break,
                    FlushOutcome::FlushedWithError => {
                        tokio::time::sleep(L2_FLUSH_ERROR_BACKOFF).await;
                    }
                    FlushOutcome::DeferredOnly => {
                        tokio::select! {
                            () = tokio::time::sleep(L2_FLUSH_WINDOW) => {}
                            () = inner.l2_sync_done_notify.notified() => {}
                        }
                    }
                }
            }
        })
        .await;
    }

    /// Applies a `{prefix}:billing:bal_inv` Pub/Sub payload.
    ///
    /// - `*`: atomically advances `global_min_epoch` and clears L1 / pending deltas / `l3_inflight`
    ///   without triggering a bulk thundering-herd refill.
    /// - Valid tenant UUID: atomically evicts L1 / pending delta / `l3_inflight` under a new
    ///   `target_epoch`, then schedules a jittered (`10–60 ms`) epoch-fenced L3 prefill.
    pub fn apply_invalidation_payload(&self, payload: &str) {
        let trimmed = payload.trim();
        if trimmed == "*" {
            let _install_guard = self.inner.install_lock.lock();
            let barrier = self.inner.next_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            self.inner
                .global_min_epoch
                .store(barrier, Ordering::Release);
            self.inner.tenant_epochs.clear();
            self.inner.low_dirty_queue.lock().clear();
            self.inner.high_dirty_queue.lock().clear();
            self.inner.pending_l2_deltas.clear();
            self.inner.l1.invalidate_all();
            self.inner.last_l3_fetch.invalidate_all();
            self.inner.l3_inflight.clear();
            return;
        }
        if let Ok(tenant_id) = Uuid::parse_str(trimmed) {
            let (target_epoch, target_min_epoch) = {
                let _install_guard = self.inner.install_lock.lock();
                let target_epoch = self.inner.allocate_tenant_epoch(tenant_id);
                let target_min_epoch = self.inner.global_min_epoch.load(Ordering::Acquire);
                if let Some(entry) = self.inner.pending_l2_deltas.get(&tenant_id) {
                    entry.delta.store(0, Ordering::SeqCst);
                }
                self.inner.l1.invalidate(&tenant_id);
                self.inner.last_l3_fetch.invalidate(&tenant_id);
                self.inner.l3_inflight.remove(&tenant_id);
                (target_epoch, target_min_epoch)
            };
            debug!(
                %tenant_id,
                target_epoch,
                "Evicted tenant L1 balance slot, pending delta, and inflight L3 via Pub/Sub"
            );
            if self.inner.l3_fetcher.read().is_some()
                && tokio::runtime::Handle::try_current().is_ok()
            {
                let (min_ms, max_ms) = self.inner.bal_inv_jitter_ms;
                let jitter_ms = if max_ms <= min_ms {
                    min_ms
                } else {
                    rand::rng().random_range(min_ms..=max_ms)
                };
                let cache = self.clone();
                tokio::spawn(async move {
                    if jitter_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                    }
                    if cache.inner.is_exact_tenant_epoch(tenant_id, target_epoch)
                        && cache.inner.global_min_epoch.load(Ordering::Acquire) == target_min_epoch
                        && cache.inner.l1.get(&tenant_id).is_none()
                    {
                        cache.trigger_l3_singleflight_fenced(
                            tenant_id,
                            Some(target_epoch),
                            target_min_epoch,
                        );
                    }
                });
            }
        }
    }

    /// Returns `true` when the last authoritative L3 fetch for `tenant_id` was more than 1s ago
    /// (or has never occurred), allowing a singleflight L3 recheck before rejecting with `402`.
    #[must_use]
    pub fn should_recheck_l3(&self, tenant_id: Uuid) -> bool {
        self.inner
            .last_l3_fetch
            .get(&tenant_id)
            .is_none_or(|fetched_at| fetched_at.elapsed() > L3_RECHECK_MIN_INTERVAL)
    }

    fn spawn_l3_singleflight_fenced<F, Fut>(
        &self,
        tenant_id: Uuid,
        captured_epoch: Option<u64>,
        captured_min_epoch: u64,
        fetch: F,
    ) -> watch::Receiver<Option<Result<Decimal, String>>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        match self.inner.l3_inflight.entry(tenant_id) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().rx.clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let slot_id = self.inner.next_l3_slot_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                entry.insert(InflightL3Slot {
                    slot_id,
                    rx: rx.clone(),
                });
                let cache = self.clone();
                tokio::spawn(async move {
                    struct CleanupGuard {
                        inner: Arc<BalanceCacheInner>,
                        tenant_id: Uuid,
                        slot_id: u64,
                    }
                    impl Drop for CleanupGuard {
                        fn drop(&mut self) {
                            let _ = self
                                .inner
                                .l3_inflight
                                .remove_if(&self.tenant_id, |_, slot| slot.slot_id == self.slot_id);
                        }
                    }
                    let _guard = CleanupGuard {
                        inner: Arc::clone(&cache.inner),
                        tenant_id,
                        slot_id,
                    };
                    let outcome =
                        match tokio::time::timeout(L3_SINGLEFLIGHT_HARD_TIMEOUT, fetch()).await {
                            Ok(Ok(available)) => {
                                let installed = cache.install_l3_balance_fenced(
                                    tenant_id,
                                    available,
                                    captured_epoch,
                                    captured_min_epoch,
                                );
                                if installed {
                                    Ok(available)
                                } else {
                                    debug!(
                                        %tenant_id,
                                        ?captured_epoch,
                                        captured_min_epoch,
                                        "Discarded stale L3 balance result fenced by newer epoch"
                                    );
                                    Err("l3 balance fetch fenced by invalidation".to_string())
                                }
                            }
                            Ok(Err(err)) => {
                                cache.inner.last_l3_fetch.insert(tenant_id, Instant::now());
                                Err(err)
                            }
                            Err(_) => {
                                cache.inner.last_l3_fetch.insert(tenant_id, Instant::now());
                                Err(format!(
                                    "l3 balance fetch timed out after {}s",
                                    L3_SINGLEFLIGHT_HARD_TIMEOUT.as_secs()
                                ))
                            }
                        };
                    let _ = tx.send(Some(outcome));
                });
                rx
            }
        }
    }

    fn install_l3_balance_fenced(
        &self,
        tenant_id: Uuid,
        available: Decimal,
        captured_epoch: Option<u64>,
        captured_min_epoch: u64,
    ) -> bool {
        if !self.inner.enabled {
            return true;
        }
        let l3_micros = decimal_to_micros(available);
        let pending_sync = {
            let _install_guard = self.inner.install_lock.lock();
            let current_min = self.inner.global_min_epoch.load(Ordering::Acquire);
            let current_ep = self.inner.exact_recorded_tenant_epoch(tenant_id);
            if current_min != captured_min_epoch || current_ep != captured_epoch {
                return false;
            }
            self.inner.install_l3_slot_inner(tenant_id, l3_micros)
        };
        if let Some(sync) = pending_sync {
            self.inner.spawn_async_l2_sync(sync);
        }
        true
    }

    fn capture_fence(&self, tenant_id: Uuid) -> (Option<u64>, u64) {
        let _install_guard = self.inner.install_lock.lock();
        (
            self.inner.exact_recorded_tenant_epoch(tenant_id),
            self.inner.global_min_epoch.load(Ordering::Acquire),
        )
    }

    fn trigger_l3_singleflight_fenced(
        &self,
        tenant_id: Uuid,
        captured_epoch: Option<u64>,
        captured_min_epoch: u64,
    ) {
        let Some(fetcher) = self.inner.l3_fetcher.read().clone() else {
            return;
        };
        let _ = self.spawn_l3_singleflight_fenced(
            tenant_id,
            captured_epoch,
            captured_min_epoch,
            move || fetcher(tenant_id),
        );
    }

    /// Triggers a non-blocking singleflight L3 soft refresh using the injected `l3_fetcher`.
    pub fn trigger_l3_soft_refresh_background(&self, tenant_id: Uuid) {
        let (captured_epoch, captured_min_epoch) = self.capture_fence(tenant_id);
        self.trigger_l3_singleflight_fenced(tenant_id, captured_epoch, captured_min_epoch);
    }

    /// Triggers a non-blocking singleflight L3 recheck using the injected `l3_fetcher`
    /// (for insufficient-balance L1/L2 hits past the 1s recheck window).
    pub fn trigger_l3_recheck_background_from_fetcher(&self, tenant_id: Uuid) {
        let (captured_epoch, captured_min_epoch) = self.capture_fence(tenant_id);
        self.trigger_l3_singleflight_fenced(tenant_id, captured_epoch, captured_min_epoch);
    }

    /// 触发非阻塞的后台单飞 L3 余额刷新（若该租户已有在途回源则直接复用，不阻塞调用方）。
    #[cfg(test)]
    pub fn trigger_l3_recheck_background<F, Fut>(&self, tenant_id: Uuid, fetch: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        let (captured_epoch, captured_min_epoch) = self.capture_fence(tenant_id);
        let _ =
            self.spawn_l3_singleflight_fenced(tenant_id, captured_epoch, captured_min_epoch, fetch);
    }

    /// Singleflight L3 回源（后台 `tokio::spawn` 执行，不随调用方 500ms 超时取消）。
    ///
    /// # Errors
    ///
    /// 当 L3 回源返回错误、超过 5s 硬上限、被更新失效围栏拦截或 singleflight 通道关闭时返回错误。
    pub async fn fetch_l3_singleflight<F, Fut>(
        &self,
        tenant_id: Uuid,
        fetch: F,
    ) -> Result<Decimal, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        let (captured_epoch, captured_min_epoch) = self.capture_fence(tenant_id);
        let mut rx =
            self.spawn_l3_singleflight_fenced(tenant_id, captured_epoch, captured_min_epoch, fetch);
        match rx.wait_for(Option::is_some).await {
            Ok(guard) => guard
                .as_ref()
                .cloned()
                .unwrap_or_else(|| Err("l3 singleflight empty result".to_string())),
            Err(_) => Err("l3 singleflight channel closed".to_string()),
        }
    }

    /// Singleflight L3 回源，复用构造阶段注入的 `l3_fetcher`。
    ///
    /// # Errors
    ///
    /// 当未注入 `l3_fetcher`、L3 回源报错或超时时返回错误描述。
    pub async fn fetch_l3_singleflight_from_fetcher(
        &self,
        tenant_id: Uuid,
    ) -> Result<Decimal, String> {
        let Some(fetcher) = self.inner.l3_fetcher.read().clone() else {
            return Err("balance cache l3_fetcher not configured".to_string());
        };
        self.fetch_l3_singleflight(tenant_id, move || fetcher(tenant_id))
            .await
    }

    /// 原子比较并扣减 L1 余额槽位：
    /// - `L1ReserveOutcome::Allowed { needs_soft_refresh }`：L1 命中且余额 `>= required`，
    ///   已原子扣减 `estimated` 并排入 L2 增量队列；若充裕档跌破阈值则重插低档槽位缩短 moka TTL
    ///   并置 `needs_soft_refresh = true`。
    /// - `L1ReserveOutcome::Insufficient`：L1 命中但余额不足（未扣减）。
    /// - `L1ReserveOutcome::Miss`：L1 未命中（需回查 L2/L3）。
    #[must_use]
    pub fn try_reserve_l1(
        &self,
        tenant_id: Uuid,
        required: Decimal,
        estimated: Decimal,
    ) -> L1ReserveOutcome {
        if !self.inner.enabled {
            return L1ReserveOutcome::Miss;
        }
        let Some(slot) = self.inner.l1.get(&tenant_id) else {
            return L1ReserveOutcome::Miss;
        };
        let required_micros = decimal_to_micros(required.max(Decimal::ZERO));
        let debit_micros = decimal_to_micros(estimated.max(Decimal::ZERO));
        match slot
            .micros
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if current >= required_micros {
                    Some(current.saturating_sub(debit_micros))
                } else {
                    None
                }
            }) {
            Ok(prev_micros) => {
                let new_micros = prev_micros.saturating_sub(debit_micros);
                let was_high = slot.high_tier.load(Ordering::Acquire);
                let demoting = was_high && new_micros < self.inner.high_balance_threshold_micros;
                if debit_micros > 0 {
                    self.inner.record_l2_delta_with_tier(
                        tenant_id,
                        -debit_micros,
                        was_high && !demoting,
                    );
                }
                if demoting {
                    self.inner.ensure_queued_low(tenant_id);
                    if slot
                        .high_tier
                        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        {
                            let _install_guard = self.inner.install_lock.lock();
                            if self.inner.is_exact_tenant_epoch(tenant_id, slot.epoch) {
                                // Re-insert the SAME Arc<L1BalanceSlot> under install_lock so Moka
                                // refreshes TTL to low_ttl via expire_after_update without splitting
                                // AtomicI64 accounting or resurrecting a concurrently invalidated epoch.
                                self.inner.l1.insert(tenant_id, Arc::clone(&slot));
                            }
                        }
                        self.inner.demote_urgent_notify.notify_one();
                    }
                    return L1ReserveOutcome::Allowed {
                        needs_soft_refresh: true,
                    };
                }
                let soft_after = self.inner.soft_refresh_after(was_high);
                let needs_soft_refresh = slot.fetched_at.elapsed() >= soft_after;
                L1ReserveOutcome::Allowed { needs_soft_refresh }
            }
            Err(_) => L1ReserveOutcome::Insufficient,
        }
    }

    /// 按租户单飞回查 L2 Redis Hash（`micros`, `l3_gen`），命中时回填 L1 槽位并返回 `true`。
    pub async fn load_l2_into_l1_singleflight(&self, tenant_id: Uuid) -> bool {
        if !self.inner.enabled {
            return false;
        }
        if self.inner.l1.get(&tenant_id).is_some() {
            return true;
        }
        if !self.inner.l2.is_connected() {
            return false;
        }
        let mut rx = match self.inner.l2_inflight.entry(tenant_id) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let (tx, rx) = watch::channel(None);
                entry.insert(rx.clone());
                let cache = self.clone();
                tokio::spawn(async move {
                    struct L2CleanupGuard {
                        inner: Arc<BalanceCacheInner>,
                        tenant_id: Uuid,
                    }
                    impl Drop for L2CleanupGuard {
                        fn drop(&mut self) {
                            self.inner.l2_inflight.remove(&self.tenant_id);
                        }
                    }
                    let _guard = L2CleanupGuard {
                        inner: Arc::clone(&cache.inner),
                        tenant_id,
                    };
                    let hit = tokio::time::timeout(
                        L2_SINGLEFLIGHT_HARD_TIMEOUT,
                        cache.fetch_l2_hash_into_l1(tenant_id),
                    )
                    .await
                    .unwrap_or(false);
                    let _ = tx.send(Some(hit));
                });
                rx
            }
        };
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|g| *g)
            .unwrap_or(false)
    }

    async fn fetch_l2_hash_into_l1(&self, tenant_id: Uuid) -> bool {
        let (captured_epoch, captured_min_epoch) = self.capture_fence(tenant_id);
        let key = self.inner.redis_key(tenant_id);
        match self.inner.l2.get_balance(key).await {
            Ok(Some((l2_micros, l3_gen))) => {
                let effective_micros = {
                    let _install_guard = self.inner.install_lock.lock();
                    let current_min = self.inner.global_min_epoch.load(Ordering::Acquire);
                    let current_ep = self.inner.exact_recorded_tenant_epoch(tenant_id);
                    if current_min != captured_min_epoch || current_ep != captured_epoch {
                        return false;
                    }
                    let unflushed = self.inner.pending_delta(tenant_id);
                    let effective_micros = l2_micros.saturating_add(unflushed);
                    let is_high = effective_micros >= self.inner.high_balance_threshold_micros;
                    let epoch = self.inner.allocate_tenant_epoch(tenant_id);
                    self.inner.l1.insert(
                        tenant_id,
                        Arc::new(L1BalanceSlot {
                            micros: AtomicI64::new(effective_micros),
                            last_l2_micros: AtomicI64::new(l2_micros),
                            l3_gen: AtomicU64::new(l3_gen),
                            epoch,
                            fetched_at: Instant::now(),
                            l2_synced: AtomicBool::new(true),
                            high_tier: AtomicBool::new(is_high),
                        }),
                    );
                    effective_micros
                };
                if self.inner.pending_delta(tenant_id) != 0 {
                    self.inner.l2_sync_done_notify.notify_one();
                }
                let available = micros_to_decimal(effective_micros);
                debug!(%tenant_id, %available, l3_gen, source = "l2", "balance precheck redis hit");
                true
            }
            Ok(None) => false,
            Err(error) => {
                warn!(%tenant_id, error = %error, "balance precheck redis hash get failed");
                false
            }
        }
    }

    /// 返回缓存中的 `available_balance`（若有）。
    #[cfg(test)]
    pub async fn get_available(&self, tenant_id: Uuid) -> Option<(Decimal, BalanceCacheSource)> {
        if !self.inner.enabled {
            return None;
        }
        if let Some(slot) = self.inner.l1.get(&tenant_id) {
            let micros = slot.micros.load(Ordering::Acquire);
            let available = micros_to_decimal(micros);
            debug!(%tenant_id, %available, source = "l1", "balance precheck cache hit");
            return Some((available, BalanceCacheSource::L1));
        }
        if self.load_l2_into_l1_singleflight(tenant_id).await
            && let Some(slot) = self.inner.l1.get(&tenant_id)
        {
            let micros = slot.micros.load(Ordering::Acquire);
            return Some((micros_to_decimal(micros), BalanceCacheSource::L2));
        }
        None
    }

    /// Synchronously installs an authoritative L3 balance into L1 and asynchronously syncs L2
    /// (`SET_BALANCE_LUA` with bounded backoff retries). Never awaits Redis before installing L1.
    #[cfg(test)]
    pub fn put_available(&self, tenant_id: Uuid, available: Decimal) {
        if !self.inner.enabled {
            return;
        }
        let l3_micros = decimal_to_micros(available);
        let pending_sync = {
            let _install_guard = self.inner.install_lock.lock();
            self.inner.install_l3_slot_inner(tenant_id, l3_micros)
        };
        if let Some(sync) = pending_sync {
            self.inner.spawn_async_l2_sync(sync);
        }
    }

    /// Startup bulk warmup: directly installs fetched balances into L1 and asynchronously syncs
    /// them to L2 in bounded-concurrency batches, skipping any tenant already touched by hot
    /// traffic or `bal_inv` invalidation. Never queries PG.
    pub fn put_warm_balances(&self, rows: Vec<(Uuid, Decimal)>) -> usize {
        if !self.inner.enabled || rows.is_empty() {
            return 0;
        }
        let mut installed_count = 0usize;
        let mut pending_l2_syncs = Vec::with_capacity(rows.len());
        for (tenant_id, available) in rows {
            let l3_micros = decimal_to_micros(available);
            let sync = {
                let _install_guard = self.inner.install_lock.lock();
                if self.inner.l1.get(&tenant_id).is_some()
                    || self.inner.tenant_epochs.contains_key(&tenant_id)
                {
                    continue;
                }
                installed_count += 1;
                self.inner.install_l3_slot_inner(tenant_id, l3_micros)
            };
            if let Some(sync) = sync {
                pending_l2_syncs.push(sync);
            }
        }
        if !pending_l2_syncs.is_empty() && tokio::runtime::Handle::try_current().is_ok() {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let sem = Arc::new(Semaphore::new(WARMUP_L2_CONCURRENCY));
                let mut set = tokio::task::JoinSet::new();
                for sync in pending_l2_syncs {
                    let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                        break;
                    };
                    let inner_clone = Arc::clone(&inner);
                    set.spawn(async move {
                        let _permit = permit;
                        inner_clone.sync_l2_balance_with_retry(sync).await;
                    });
                }
                while set.join_next().await.is_some() {}
            });
        }
        installed_count
    }

    /// Captures a consistent epoch fence under `install_lock` prior to querying PG
    /// for background idle keepalive.
    #[must_use]
    pub fn snapshot_idle_refresh_fence(&self) -> IdleRefreshFence {
        let _install_guard = self.inner.install_lock.lock();
        let global_min_epoch = self.inner.global_min_epoch.load(Ordering::Acquire);
        let tenant_epochs = self
            .inner
            .tenant_epochs
            .iter()
            .map(|entry| (*entry.key(), *entry.value()))
            .collect();
        IdleRefreshFence {
            global_min_epoch,
            tenant_epochs,
        }
    }

    fn is_fenced_for_idle_refresh(&self, tenant_id: Uuid, fence: &IdleRefreshFence) -> bool {
        self.inner.global_min_epoch.load(Ordering::Acquire) != fence.global_min_epoch
            || self.inner.exact_recorded_tenant_epoch(tenant_id) != fence.tenant_epoch(tenant_id)
    }

    fn is_hot_or_pending_for_idle_refresh(&self, tenant_id: Uuid) -> bool {
        if self.inner.pending_delta(tenant_id) != 0
            || self.inner.l3_inflight.contains_key(&tenant_id)
            || self.inner.l2_inflight.contains_key(&tenant_id)
        {
            return true;
        }
        let half_life = self.inner.high_balance_l1_ttl / 2;
        self.inner
            .l1
            .get(&tenant_id)
            .is_some_and(|slot| slot.fetched_at.elapsed() < half_life)
    }

    fn l1_slot_fingerprint(&self, tenant_id: Uuid) -> Option<(u64, i64)> {
        self.inner
            .l1
            .get(&tenant_id)
            .map(|slot| (slot.epoch, slot.micros.load(Ordering::Acquire)))
    }

    async fn refresh_l1_from_l2_if_idle(
        &self,
        tenant_id: Uuid,
        fence: &IdleRefreshFence,
    ) -> IdleL2RefreshOutcome {
        let before_l1 = self.l1_slot_fingerprint(tenant_id);
        let key = self.inner.redis_key(tenant_id);
        match self.inner.l2.get_balance(key).await {
            Ok(Some((l2_micros, l3_gen))) => {
                if l2_micros < self.inner.high_balance_threshold_micros {
                    return IdleL2RefreshOutcome::LowTier;
                }
                let _install_guard = self.inner.install_lock.lock();
                if self.is_fenced_for_idle_refresh(tenant_id, fence) {
                    return IdleL2RefreshOutcome::Fenced;
                }
                if self.is_hot_or_pending_for_idle_refresh(tenant_id)
                    || self.l1_slot_fingerprint(tenant_id) != before_l1
                {
                    return IdleL2RefreshOutcome::HotOrPending;
                }
                let epoch = self.inner.allocate_tenant_epoch(tenant_id);
                self.inner.l1.insert(
                    tenant_id,
                    Arc::new(L1BalanceSlot {
                        micros: AtomicI64::new(l2_micros),
                        last_l2_micros: AtomicI64::new(l2_micros),
                        l3_gen: AtomicU64::new(l3_gen),
                        epoch,
                        fetched_at: Instant::now(),
                        l2_synced: AtomicBool::new(true),
                        high_tier: AtomicBool::new(true),
                    }),
                );
                IdleL2RefreshOutcome::FilledFromL2
            }
            Ok(None) => IdleL2RefreshOutcome::Miss(before_l1),
            Err(error) => {
                warn!(
                    %tenant_id,
                    error = %error,
                    "balance idle keepalive L2 read failed; skipping tenant"
                );
                IdleL2RefreshOutcome::Error
            }
        }
    }

    async fn sync_l2_balance_nx_with_retry(&self, sync: PendingL2Sync) {
        let key = self.inner.redis_key(sync.tenant_id);
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..=self.inner.l2_set_retry_backoffs.len() {
            if !self
                .inner
                .is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch)
            {
                return;
            }
            match self
                .inner
                .l2
                .set_balance_nx(
                    key.clone(),
                    sync.l3_micros,
                    sync.local_gen,
                    sync.l2_ttl_secs,
                )
                .await
            {
                Ok(redis_gen) if redis_gen > 0 => {
                    if !self
                        .inner
                        .is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch)
                    {
                        return;
                    }
                    if let Some(slot) = self.inner.l1.get(&sync.tenant_id)
                        && slot.epoch == sync.installed_epoch
                    {
                        slot.l3_gen
                            .fetch_max(redis_gen.max(sync.local_gen), Ordering::AcqRel);
                        slot.l2_synced.store(true, Ordering::Release);
                        if self.inner.pending_delta(sync.tenant_id) != 0 {
                            self.inner.l2_sync_done_notify.notify_one();
                        }
                    }
                    return;
                }
                Ok(_) => {
                    // Another replica already populated L2 concurrently; align L1 to Redis.
                    if !self
                        .inner
                        .is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch)
                    {
                        return;
                    }
                    let aligned = self.fetch_l2_hash_into_l1(sync.tenant_id).await;
                    if !aligned
                        && self
                            .inner
                            .is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch)
                    {
                        if let Some(slot) = self.inner.l1.get(&sync.tenant_id)
                            && slot.epoch == sync.installed_epoch
                        {
                            self.inner.l1.invalidate(&sync.tenant_id);
                        }
                        self.inner.l2_sync_done_notify.notify_one();
                    }
                    return;
                }
                Err(error) => {
                    last_error = Some(error);
                    if let Some(&backoff) = self.inner.l2_set_retry_backoffs.get(attempt) {
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        }
        if self
            .inner
            .is_exact_tenant_epoch(sync.tenant_id, sync.installed_epoch)
        {
            if let Some(slot) = self.inner.l1.get(&sync.tenant_id)
                && slot.epoch == sync.installed_epoch
            {
                self.inner.l1.invalidate(&sync.tenant_id);
            }
            warn!(
                tenant_id = %sync.tenant_id,
                error = ?last_error,
                "balance idle keepalive Redis SET NX failed after retries; evicted L1 slot"
            );
            self.inner.l2_sync_done_notify.notify_one();
        }
    }

    fn try_install_idle_l3_slot(
        &self,
        tenant_id: Uuid,
        l3_micros: i64,
        fence: &IdleRefreshFence,
        expected_l1: ExpectedL1Fingerprint,
    ) -> Result<Option<PendingL2Sync>, bool> {
        let _install_guard = self.inner.install_lock.lock();
        if self.is_fenced_for_idle_refresh(tenant_id, fence) {
            return Err(true);
        }
        let l1_changed = match expected_l1 {
            ExpectedL1Fingerprint::Any => false,
            ExpectedL1Fingerprint::MustMatch(before) => {
                self.l1_slot_fingerprint(tenant_id) != before
            }
        };
        if self.is_hot_or_pending_for_idle_refresh(tenant_id) || l1_changed {
            return Err(false);
        }
        let installed_epoch = self.inner.allocate_tenant_epoch(tenant_id);
        let local_gen = self.inner.allocate_l3_gen();
        let l2_connected = self.inner.l2.is_connected();
        self.inner.l1.insert(
            tenant_id,
            Arc::new(L1BalanceSlot {
                micros: AtomicI64::new(l3_micros),
                last_l2_micros: AtomicI64::new(l3_micros),
                l3_gen: AtomicU64::new(local_gen),
                epoch: installed_epoch,
                fetched_at: Instant::now(),
                l2_synced: AtomicBool::new(!l2_connected),
                high_tier: AtomicBool::new(true),
            }),
        );
        self.inner.last_l3_fetch.insert(tenant_id, Instant::now());
        Ok(l2_connected.then_some(PendingL2Sync {
            tenant_id,
            l3_micros,
            local_gen,
            l2_ttl_secs: self.inner.high_balance_l2_ttl_secs,
            installed_epoch,
        }))
    }

    /// Background low-frequency idempotent keepalive for idle high-balance tenants.
    ///
    /// Enforces all four non-interference fences:
    /// 1. Skips fresh L1 slots (`elapsed < high_balance_l1_ttl / 2`), pending deltas, and inflight fetches.
    /// 2. Verifies epoch monotonicity and zero concurrent L1 mutation against `fence`.
    /// 3. Prefers read-only Redis L2 refresh; backfills L2 only via `SET_BALANCE_NX_LUA` on L2 miss.
    /// 4. Restricts keepalive strictly to high-balance accounts (`>= high_balance_threshold`).
    pub async fn refresh_idle_balances(
        &self,
        fence: IdleRefreshFence,
        rows: Vec<(Uuid, Decimal)>,
    ) -> IdleRefreshStats {
        let mut stats = IdleRefreshStats::default();
        if !self.inner.enabled || rows.is_empty() {
            return stats;
        }
        let mut pending_l2_nx_syncs = Vec::new();
        for (tenant_id, available) in rows {
            let l3_micros = decimal_to_micros(available);
            if l3_micros < self.inner.high_balance_threshold_micros {
                stats.skipped_low_tier += 1;
                continue;
            }
            if self.is_fenced_for_idle_refresh(tenant_id, &fence) {
                stats.skipped_fenced += 1;
                continue;
            }
            if self.is_hot_or_pending_for_idle_refresh(tenant_id) {
                stats.skipped_hot_or_pending += 1;
                continue;
            }
            let expected_l1 = if self.inner.l2.is_connected() {
                match self.refresh_l1_from_l2_if_idle(tenant_id, &fence).await {
                    IdleL2RefreshOutcome::FilledFromL2 => {
                        stats.filled_from_l2 += 1;
                        continue;
                    }
                    IdleL2RefreshOutcome::HotOrPending => {
                        stats.skipped_hot_or_pending += 1;
                        continue;
                    }
                    IdleL2RefreshOutcome::Fenced => {
                        stats.skipped_fenced += 1;
                        continue;
                    }
                    IdleL2RefreshOutcome::LowTier => {
                        stats.skipped_low_tier += 1;
                        continue;
                    }
                    IdleL2RefreshOutcome::Error => continue,
                    IdleL2RefreshOutcome::Miss(before_l1) => {
                        ExpectedL1Fingerprint::MustMatch(before_l1)
                    }
                }
            } else {
                ExpectedL1Fingerprint::Any
            };
            match self.try_install_idle_l3_slot(tenant_id, l3_micros, &fence, expected_l1) {
                Ok(maybe_sync) => {
                    stats.installed_from_l3 += 1;
                    if let Some(sync) = maybe_sync {
                        pending_l2_nx_syncs.push(sync);
                    }
                }
                Err(true) => stats.skipped_fenced += 1,
                Err(false) => stats.skipped_hot_or_pending += 1,
            }
        }
        if !pending_l2_nx_syncs.is_empty() {
            let sem = Arc::new(Semaphore::new(WARMUP_L2_CONCURRENCY));
            let mut set = tokio::task::JoinSet::new();
            for sync in pending_l2_nx_syncs {
                let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                    break;
                };
                let cache = self.clone();
                set.spawn(async move {
                    let _permit = permit;
                    cache.sync_l2_balance_nx_with_retry(sync).await;
                });
            }
            while set.join_next().await.is_some() {}
        }
        stats
    }

    /// 请求前单次本地原子预占（`0 ms` 无网络 IO）：扣减 L1 槽位并排队后台 `25 ms` 微批同步 L2。
    pub fn reserve(&self, tenant_id: Uuid, estimated: Decimal) {
        if !self.inner.enabled || estimated <= Decimal::ZERO {
            return;
        }
        let debit_micros = decimal_to_micros(estimated);
        if debit_micros <= 0 {
            return;
        }
        self.inner.record_delta(tenant_id, -debit_micros);
    }

    /// 非计费响应（4xx/5xx/缓存命中/幂等重放/异常提前中止）全额归还请求前预占额度，保留既有 TTL。
    pub fn release(&self, tenant_id: Uuid, reserved: Decimal) {
        self.settle(tenant_id, reserved, Decimal::ZERO);
    }

    /// 响应后差额结算（纯内存完成，后台微批同步 L2）：
    /// - `actual_billable == reserved`：预占已精确扣减，零额外操作（彻底消除双扣！）；
    /// - `actual_billable < reserved`：归还差额 `reserved - actual_billable`；
    /// - `actual_billable > reserved`：补扣差额 `actual_billable - reserved`。
    pub fn settle(&self, tenant_id: Uuid, reserved: Decimal, actual_billable: Decimal) {
        if !self.inner.enabled {
            return;
        }
        let reserved_micros = decimal_to_micros(reserved.max(Decimal::ZERO));
        let actual_micros = decimal_to_micros(actual_billable.max(Decimal::ZERO));
        let delta_micros = reserved_micros.saturating_sub(actual_micros);
        if delta_micros != 0 {
            self.inner.record_delta(tenant_id, delta_micros);
        }
    }
}

/// 与 `mazbri_billing::BillingServiceConfig` 默认 `min_balance_ratio` 保持单一真源对齐：
/// required = `estimated_cost` + `estimated_cost` * `min_balance_ratio`。
#[must_use]
pub fn required_available(estimated_cost: Decimal) -> Decimal {
    let ratio = mazbri_billing::BillingServiceConfig::default().min_balance_ratio;
    estimated_cost + estimated_cost * ratio
}

pub type SharedBalancePrecheckCache = Arc<BalancePrecheckCache>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MockL2State {
        entries: HashMap<String, (i64, u64, usize)>,
        set_calls: usize,
        set_nx_calls: usize,
        adjust_batch_calls: usize,
        adjust_item_calls: usize,
        get_gate_used: bool,
        fail_next_sets: usize,
        always_fail_set: bool,
    }

    struct ArcMockL2Backend {
        state: Arc<Mutex<MockL2State>>,
        set_gate: Option<Arc<Notify>>,
        set_started: Option<Arc<Notify>>,
        get_gate: Option<Arc<Notify>>,
        get_started: Option<Arc<Notify>>,
        set_nx_gate: Option<Arc<Notify>>,
        set_nx_started: Option<Arc<Notify>>,
    }

    impl ArcMockL2Backend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Arc::new(Mutex::new(MockL2State::default())),
                set_gate: None,
                set_started: None,
                get_gate: None,
                get_started: None,
                set_nx_gate: None,
                set_nx_started: None,
            })
        }

        fn with_set_gate(set_started: Arc<Notify>, set_gate: Arc<Notify>) -> Arc<Self> {
            Arc::new(Self {
                state: Arc::new(Mutex::new(MockL2State::default())),
                set_gate: Some(set_gate),
                set_started: Some(set_started),
                get_gate: None,
                get_started: None,
                set_nx_gate: None,
                set_nx_started: None,
            })
        }

        fn with_get_gate(get_started: Arc<Notify>, get_gate: Arc<Notify>) -> Arc<Self> {
            Arc::new(Self {
                state: Arc::new(Mutex::new(MockL2State::default())),
                set_gate: None,
                set_started: None,
                get_gate: Some(get_gate),
                get_started: Some(get_started),
                set_nx_gate: None,
                set_nx_started: None,
            })
        }

        fn with_set_nx_gate(set_nx_started: Arc<Notify>, set_nx_gate: Arc<Notify>) -> Arc<Self> {
            Arc::new(Self {
                state: Arc::new(Mutex::new(MockL2State::default())),
                set_gate: None,
                set_started: None,
                get_gate: None,
                get_started: None,
                set_nx_gate: Some(set_nx_gate),
                set_nx_started: Some(set_nx_started),
            })
        }

        fn seed_entry(&self, key: String, micros: i64, l3_gen: u64, ttl_secs: usize) {
            self.state
                .lock()
                .entries
                .insert(key, (micros, l3_gen, ttl_secs));
        }

        fn get_entry(&self, key: &str) -> Option<(i64, u64, usize)> {
            self.state.lock().entries.get(key).copied()
        }

        fn set_calls(&self) -> usize {
            self.state.lock().set_calls
        }

        fn set_nx_calls(&self) -> usize {
            self.state.lock().set_nx_calls
        }

        fn adjust_counts(&self) -> (usize, usize) {
            let st = self.state.lock();
            (st.adjust_batch_calls, st.adjust_item_calls)
        }

        fn set_fail_next(&self, count: usize) {
            self.state.lock().fail_next_sets = count;
        }

        fn set_always_fail(&self, always: bool) {
            self.state.lock().always_fail_set = always;
        }
    }

    impl L2BalanceBackend for ArcMockL2Backend {
        fn is_connected(&self) -> bool {
            true
        }

        fn get_balance(&self, key: String) -> L2GetFuture {
            let state = Arc::clone(&self.state);
            let get_gate = self.get_gate.clone();
            let get_started = self.get_started.clone();
            Box::pin(async move {
                let (snapshot, should_gate) = {
                    let mut st = state.lock();
                    let snap = st.entries.get(&key).map(|&(m, g, _)| (m, g));
                    let gate_now = get_gate.is_some() && !st.get_gate_used;
                    if gate_now {
                        st.get_gate_used = true;
                    }
                    (snap, gate_now)
                };
                if should_gate {
                    if let Some(started) = get_started {
                        started.notify_one();
                    }
                    if let Some(gate) = get_gate {
                        gate.notified().await;
                    }
                }
                Ok(snapshot)
            })
        }

        fn set_balance(
            &self,
            key: String,
            micros: i64,
            local_gen: u64,
            ttl_secs: usize,
        ) -> L2SetFuture {
            let state = Arc::clone(&self.state);
            let set_gate = self.set_gate.clone();
            let set_started = self.set_started.clone();
            Box::pin(async move {
                if let Some(started) = set_started {
                    started.notify_one();
                }
                if let Some(gate) = set_gate {
                    gate.notified().await;
                }
                let mut st = state.lock();
                st.set_calls += 1;
                if st.always_fail_set {
                    anyhow::bail!("simulated redis SET failure");
                }
                if st.fail_next_sets > 0 {
                    st.fail_next_sets -= 1;
                    anyhow::bail!("simulated transient redis SET failure");
                }
                let prev_gen = st.entries.get(&key).map_or(0, |&(_, g, _)| g);
                let new_gen = (prev_gen + 1).max(local_gen);
                st.entries.insert(key, (micros, new_gen, ttl_secs));
                Ok(new_gen)
            })
        }

        fn set_balance_nx(
            &self,
            key: String,
            micros: i64,
            local_gen: u64,
            ttl_secs: usize,
        ) -> L2SetFuture {
            let state = Arc::clone(&self.state);
            let set_nx_gate = self.set_nx_gate.clone();
            let set_nx_started = self.set_nx_started.clone();
            Box::pin(async move {
                if let Some(started) = set_nx_started {
                    started.notify_one();
                }
                if let Some(gate) = set_nx_gate {
                    gate.notified().await;
                }
                let mut st = state.lock();
                st.set_nx_calls += 1;
                if st.always_fail_set {
                    anyhow::bail!("simulated redis SET NX failure");
                }
                if st.fail_next_sets > 0 {
                    st.fail_next_sets -= 1;
                    anyhow::bail!("simulated transient redis SET NX failure");
                }
                if st.entries.contains_key(&key) {
                    return Ok(0);
                }
                st.entries.insert(key, (micros, local_gen, ttl_secs));
                Ok(local_gen)
            })
        }

        fn adjust_batch(&self, keys_and_args: Vec<(String, i64, u64)>) -> L2AdjustBatchFuture {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                let mut st = state.lock();
                st.adjust_batch_calls += 1;
                st.adjust_item_calls += keys_and_args.len();
                let mut results = Vec::with_capacity(keys_and_args.len());
                for (key, delta, slot_gen) in keys_and_args {
                    if let Some((cur_micros, cur_gen, ttl)) = st.entries.get(&key).copied() {
                        let new_micros = if cur_gen > slot_gen && delta >= 0 {
                            cur_micros
                        } else {
                            cur_micros.saturating_add(delta)
                        };
                        st.entries.insert(key, (new_micros, cur_gen, ttl));
                        results.push(Some((new_micros, cur_gen)));
                    } else {
                        results.push(None);
                    }
                }
                Ok(results)
            })
        }
    }

    fn disconnected_cache() -> BalancePrecheckCache {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").expect("parse redis url");
        BalancePrecheckCache::new(
            redis,
            &BalanceCacheConfig {
                enabled: true,
                l1_ttl: Duration::from_secs(5),
                l2_ttl_secs: 10,
                high_balance_threshold: Decimal::from(500),
                high_balance_l1_ttl: Duration::from_secs(35),
                high_balance_l2_ttl_secs: 120,
                l1_max_capacity: 1000,
            },
        )
    }

    fn mock_l2_cache(
        l2: Arc<ArcMockL2Backend>,
        config: &BalanceCacheConfig,
        retry_backoffs: [Duration; 3],
        bal_inv_jitter_ms: (u64, u64),
    ) -> BalancePrecheckCache {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").expect("parse redis url");
        BalancePrecheckCache::with_backend(redis, l2, config, retry_backoffs, bal_inv_jitter_ms)
    }

    #[test]
    fn micro_yuan_roundtrip_is_lossless_to_six_decimals() {
        for raw in ["0", "0.000001", "0.001", "10.123456", "99999999.999999"] {
            let dec = Decimal::from_str_exact(raw).expect("decimal");
            assert_eq!(
                micros_to_decimal(decimal_to_micros(dec)).normalize(),
                dec.normalize()
            );
        }
    }

    #[tokio::test]
    async fn reserve_then_settle_equal_does_not_double_subtract_and_release_restores() {
        let cache = disconnected_cache();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        cache.put_available(tenant_a, Decimal::from_str_exact("1.000000").unwrap());
        cache.put_available(tenant_b, Decimal::from_str_exact("5.000000").unwrap());

        let est = Decimal::from_str_exact("0.100000").unwrap();
        // Billable 200 OK: reserve(0.1) + settle(0.1, 0.1) => net deduction is 0.1, NOT 0.2!
        cache.reserve(tenant_a, est);
        cache.settle(tenant_a, est, est);
        let (after_billable, _) = cache.get_available(tenant_a).await.expect("hit l1");
        assert_eq!(after_billable, Decimal::from_str_exact("0.900000").unwrap());

        // Non-billable 4xx/5xx/replay: reserve(0.1) + release(0.1) => balance fully restored!
        cache.reserve(tenant_a, est);
        cache.release(tenant_a, est);
        let (after_release, _) = cache.get_available(tenant_a).await.expect("hit l1");
        assert_eq!(after_release, Decimal::from_str_exact("0.900000").unwrap());

        // Net-zero tenant_b reserve + release in same window skips Redis batch completely.
        cache.reserve(tenant_b, est);
        cache.release(tenant_b, est);
        let (batches, deferred) = cache.inner.drain_dirty_batches();
        assert_eq!(deferred, 0);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].tenant_id, tenant_a);
        assert_eq!(batches[0][0].delta, -100_000);

        // Targeted Pub/Sub invalidation evicts ONLY tenant_a and clears its pending delta.
        cache.reserve(tenant_a, est);
        cache.apply_invalidation_payload(&tenant_a.to_string());
        assert_eq!(cache.inner.pending_delta(tenant_a), 0);
        assert!(cache.get_available(tenant_a).await.is_none());
        assert!(cache.get_available(tenant_b).await.is_some());
    }

    #[tokio::test]
    async fn l2_batch_reconciles_multi_replica_drift_and_fences_stale_epochs() {
        let cache = disconnected_cache();
        let tenant = Uuid::new_v4();
        cache.put_available(tenant, Decimal::from_str_exact("1.000000").unwrap());

        // First local reserve (-0.10) drained for L2 flush.
        cache.reserve(tenant, Decimal::from_str_exact("0.100000").unwrap());
        let (batches, _) = cache.inner.drain_dirty_batches();
        assert_eq!(batches.len(), 1);

        // Concurrent local reserve (-0.05) happens while L2 pipeline is in flight.
        cache.reserve(tenant, Decimal::from_str_exact("0.050000").unwrap());

        // Another replica also deducted 0.20 on Redis, so Redis returns 0.70 (700_000) instead of 0.90.
        cache
            .inner
            .apply_l2_batch_results(&batches[0], vec![Some((700_000, batches[0][0].l3_gen))]);
        let (reconciled, _) = cache.get_available(tenant).await.expect("hit l1");
        // Expected L1: 0.70 (L2) - 0.05 (local in-flight) = 0.65.
        assert_eq!(reconciled, Decimal::from_str_exact("0.650000").unwrap());

        // Drain the in-flight -0.05 batch, then simulate authoritative L3 refresh (bumps epoch) before L2 reply.
        let (stale_batch, _) = cache.inner.drain_dirty_batches();
        cache.put_available(tenant, Decimal::from_str_exact("10.000000").unwrap());
        cache.inner.apply_l2_batch_results(
            &stale_batch[0],
            vec![Some((100_000, stale_batch[0][0].l3_gen))],
        );
        let (fresh, _) = cache.get_available(tenant).await.expect("hit fresh l1");
        assert_eq!(fresh, Decimal::from_str_exact("10.000000").unwrap());

        // When L2 TTL expires (`None`), current-epoch L1 slot is evicted to force L3 re-read.
        cache.reserve(tenant, Decimal::from_str_exact("0.100000").unwrap());
        let (exp_batch, _) = cache.inner.drain_dirty_batches();
        cache
            .inner
            .apply_l2_batch_results(&exp_batch[0], vec![None]);
        assert!(cache.get_available(tenant).await.is_none());
    }

    #[tokio::test]
    async fn atomic_try_reserve_l1_prevents_concurrent_overspend_and_requeue_preserves_deltas() {
        let cache = disconnected_cache();
        let tenant = Uuid::new_v4();
        cache.put_available(tenant, Decimal::from_str_exact("0.250000").unwrap());
        let est = Decimal::from_str_exact("0.100000").unwrap();
        let req = required_available(est); // 0.11

        // 0.25 -> 0.15 (ok), 0.15 -> 0.05 (ok), 0.05 < 0.11 (rejected atomically!)
        assert_eq!(
            cache.try_reserve_l1(tenant, req, est),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: false
            }
        );
        assert_eq!(
            cache.try_reserve_l1(tenant, req, est),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: false
            }
        );
        assert_eq!(
            cache.try_reserve_l1(tenant, req, est),
            L1ReserveOutcome::Insufficient
        );
        let (remaining, _) = cache.get_available(tenant).await.expect("l1 hit");
        assert_eq!(remaining, Decimal::from_str_exact("0.050000").unwrap());

        // Disconnected flush must NOT lose pending deltas.
        assert_eq!(
            cache.inner.flush_all_pending_to_redis().await,
            FlushOutcome::Idle
        );
        assert_eq!(cache.inner.pending_delta(tenant), -200_000);

        // Simulated Redis error requeues current-epoch deltas back into pending + dirty_queue.
        let (batches, _) = cache.inner.drain_dirty_batches();
        assert_eq!(cache.inner.pending_delta(tenant), 0);
        cache.inner.requeue_failed_batch(&batches[0]);
        assert_eq!(cache.inner.pending_delta(tenant), -200_000);
    }

    #[tokio::test]
    async fn l3_singleflight_survives_caller_timeout_and_populates_cache() {
        let cache = disconnected_cache();
        let tenant = Uuid::new_v4();
        let calls = Arc::new(AtomicU64::new(0));

        let c1 = Arc::clone(&calls);
        let timed_out = tokio::time::timeout(
            Duration::from_millis(20),
            cache.fetch_l3_singleflight(tenant, move || async move {
                c1.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(Decimal::from_str_exact("42.500000").unwrap())
            }),
        )
        .await;
        assert!(timed_out.is_err(), "caller should time out at 20ms");

        // Concurrent second caller joins the same in-flight fetch instead of spawning a second one.
        let c2 = Arc::clone(&calls);
        let joined = cache
            .fetch_l3_singleflight(tenant, move || async move {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(Decimal::from_str_exact("99.000000").unwrap())
            })
            .await
            .expect("joined singleflight succeeds");
        assert_eq!(joined, Decimal::from_str_exact("42.500000").unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let (cached, source) = cache
            .get_available(tenant)
            .await
            .expect("detached singleflight populated L1");
        assert_eq!(source, BalanceCacheSource::L1);
        assert_eq!(cached, Decimal::from_str_exact("42.500000").unwrap());
    }

    #[tokio::test]
    async fn trigger_l3_recheck_background_is_non_blocking_and_deduplicated() {
        let cache = disconnected_cache();
        let tenant = Uuid::new_v4();
        let calls = Arc::new(AtomicU64::new(0));
        let started = Instant::now();

        for _ in 0..8 {
            let calls_clone = Arc::clone(&calls);
            cache.trigger_l3_recheck_background(tenant, move || async move {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(Decimal::from_str_exact("12.340000").unwrap())
            });
        }
        assert!(
            started.elapsed() < Duration::from_millis(20),
            "background trigger must return immediately without awaiting L3"
        );

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (cached, source) = cache
            .get_available(tenant)
            .await
            .expect("background recheck populated L1");
        assert_eq!(source, BalanceCacheSource::L1);
        assert_eq!(cached, Decimal::from_str_exact("12.340000").unwrap());
        assert!(!cache.should_recheck_l3(tenant));
    }

    /// Soft refresh + in-flight `SET_BALANCE_LUA`: concurrent `try_reserve_l1` deductions are
    /// conserved across L1, `pending_l2_deltas`, and `ADJUST_LUA`; transient `SET` failure recovers
    /// via retry; exhausted retries evict the L1 slot without stranding flushes.
    #[tokio::test]
    async fn soft_refresh_and_inflight_set_conserve_deductions_and_handle_retries() {
        let set_started = Arc::new(Notify::new());
        let set_gate = Arc::new(Notify::new());
        let l2 = ArcMockL2Backend::with_set_gate(Arc::clone(&set_started), Arc::clone(&set_gate));
        // Fail first SET attempt so retry recovery is exercised.
        l2.set_fail_next(1);
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [
                Duration::from_millis(10),
                Duration::from_millis(10),
                Duration::from_millis(10),
            ],
            (0, 0),
        );
        let tenant = Uuid::now_v7();
        let est = Decimal::from_str_exact("10.000000").unwrap();
        let req = required_available(est);

        // Install L3=100 -> L1=100 immediately while SET_BALANCE_LUA is paused on `set_gate`.
        cache.put_available(tenant, Decimal::from(100));
        set_started.notified().await;

        // While SET_BALANCE_LUA is in flight, execute two L1 reserves (-10 each -> L1=80, pending=-20).
        assert_eq!(
            cache.try_reserve_l1(tenant, req, est),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: false
            }
        );
        assert_eq!(
            cache.try_reserve_l1(tenant, req, est),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: false
            }
        );
        assert_eq!(cache.inner.pending_delta(tenant), -20_000_000);
        // Before SET completes, drain_dirty_batches defers this tenant and returns DeferredOnly.
        assert_eq!(
            cache.inner.flush_all_pending_to_redis().await,
            FlushOutcome::DeferredOnly
        );
        assert_eq!(cache.inner.pending_delta(tenant), -20_000_000);

        // Release first (failing) SET attempt, then release second (succeeding) retry attempt.
        set_gate.notify_one();
        set_started.notified().await;
        set_gate.notify_one();

        // Wait for async SET retry + flush worker to settle.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cache.inner.flush_all_pending_to_redis().await;

        let (l1_bal, _) = cache.get_available(tenant).await.expect("l1 present");
        let l2_key = cache.inner.redis_key(tenant);
        let (l2_micros, _, l2_ttl) = l2.get_entry(&l2_key).expect("l2 populated after retry");
        assert_eq!(l1_bal, Decimal::from(80));
        assert_eq!(micros_to_decimal(l2_micros), Decimal::from(80));
        assert_eq!(cache.inner.pending_delta(tenant), 0);
        assert_eq!(l2_ttl, 10, "low-tier tenant must use low l2_ttl_secs");
        assert_eq!(l2.set_calls(), 2, "initial failed SET + 1 successful retry");

        // Now test retry exhaustion: permanent SET failure evicts L1 slot so flush doesn't wedge.
        let failing_l2 = ArcMockL2Backend::new();
        failing_l2.set_always_fail(true);
        let fail_cache = mock_l2_cache(
            Arc::clone(&failing_l2),
            &BalanceCacheConfig::default(),
            [
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(5),
            ],
            (0, 0),
        );
        let tenant2 = Uuid::now_v7();
        fail_cache.put_available(tenant2, Decimal::from(50));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            failing_l2.set_calls(),
            4,
            "1 initial attempt + 3 retries expected"
        );
        assert!(
            fail_cache.inner.l1.get(&tenant2).is_none(),
            "exhausted SET retries must evict L1 slot"
        );
    }

    /// High-tier tenant crossing below threshold re-inserts a low-tier slot to shorten moka TTL,
    /// and a raw high L3 value arriving before pending debits settle cannot re-promote it.
    #[tokio::test]
    async fn demotion_shortens_moka_ttl_and_raw_l3_cannot_repromote_over_pending_debit() {
        let cfg = BalanceCacheConfig {
            enabled: true,
            l1_ttl: Duration::from_millis(120),
            l2_ttl_secs: 10,
            high_balance_threshold: Decimal::from(500),
            high_balance_l1_ttl: Duration::from_secs(5),
            high_balance_l2_ttl_secs: 120,
            l1_max_capacity: 1000,
        };
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").expect("parse redis url");
        let cache = BalancePrecheckCache::new(redis, &cfg);
        let tenant = Uuid::now_v7();

        // Start in high tier (510 >= 500).
        cache.put_available(tenant, Decimal::from(510));
        assert!(
            cache
                .inner
                .l1
                .get(&tenant)
                .expect("slot")
                .high_tier
                .load(Ordering::Acquire)
        );

        // Deduct 20 -> 490 < 500 -> demotes to low tier and flags needs_soft_refresh = true.
        let outcome = cache.try_reserve_l1(tenant, Decimal::from(20), Decimal::from(20));
        assert_eq!(
            outcome,
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: true
            }
        );
        assert!(
            !cache
                .inner
                .l1
                .get(&tenant)
                .expect("demoted slot")
                .high_tier
                .load(Ordering::Acquire)
        );

        // A raw L3 read returning 510 (async billing hasn't settled the -20 pending debit yet)
        // must compute effective_micros = 510 - 20 = 490 < 500 and stay in LOW tier!
        let (cap_ep, cap_min) = cache.capture_fence(tenant);
        assert!(cache.install_l3_balance_fenced(tenant, Decimal::from(510), cap_ep, cap_min));
        let slot_after_l3 = cache.inner.l1.get(&tenant).expect("slot after l3");
        assert_eq!(
            micros_to_decimal(slot_after_l3.micros.load(Ordering::Acquire)),
            Decimal::from(490)
        );
        assert!(
            !slot_after_l3.high_tier.load(Ordering::Acquire),
            "raw L3 value must not re-promote when effective balance (l3 + pending) < threshold"
        );

        // Wait past low_ttl (120ms) and well below high_ttl (5s): moka must expire the demoted entry!
        tokio::time::sleep(Duration::from_millis(180)).await;
        cache.inner.l1.run_pending_tasks();
        assert!(
            cache.inner.l1.get(&tenant).is_none(),
            "demoted entry must expire according to low l1_ttl (120ms), not high_balance_l1_ttl (5s)"
        );
    }

    /// Overlapping `bal_inv` fences discard slow L3 fetches from earlier invalidations,
    /// and `*` only evicts without triggering prefill.
    #[tokio::test]
    async fn bal_inv_overlapping_fence_discards_stale_l3_and_wildcard_does_not_prefill() {
        let l2 = ArcMockL2Backend::new();
        let fetch_count = Arc::new(AtomicU64::new(0));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());

        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(5),
            ],
            (5, 5),
        )
        .with_l3_fetcher({
            let fetch_count = Arc::clone(&fetch_count);
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            move |_tid| {
                let fetch_count = Arc::clone(&fetch_count);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                async move {
                    let n = fetch_count.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        first_started.notify_one();
                        release_first.notified().await;
                        Ok(Decimal::from(111))
                    } else {
                        Ok(Decimal::from(222))
                    }
                }
            }
        });

        let tenant = Uuid::now_v7();
        cache.put_available(tenant, Decimal::from(50));

        // First bal_inv triggers slow L3 fetch #1 (returns 111).
        cache.apply_invalidation_payload(&tenant.to_string());
        first_started.notified().await;

        // Second bal_inv arrives while fetch #1 is still in flight; fetch #2 returns 222.
        cache.apply_invalidation_payload(&tenant.to_string());
        tokio::time::sleep(Duration::from_millis(40)).await;
        let (bal_after_second, _) = cache.get_available(tenant).await.expect("prefilled by #2");
        assert_eq!(bal_after_second, Decimal::from(222));

        // Now release slow fetch #1 (111): epoch fence must discard it, leaving 222 intact.
        release_first.notify_one();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (bal_final, _) = cache.get_available(tenant).await.expect("still 222");
        assert_eq!(bal_final, Decimal::from(222));

        // Wildcard "*" evicts all without triggering any additional L3 prefill.
        let calls_before_wildcard = fetch_count.load(Ordering::SeqCst);
        cache.apply_invalidation_payload("*");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(cache.inner.l1.get(&tenant).is_none());
        assert_eq!(fetch_count.load(Ordering::SeqCst), calls_before_wildcard);
    }

    /// When `l2_synced == false`, `drain_dirty_batches` keeps pending deltas untouched and
    /// `flush_all_pending_to_redis` returns `DeferredOnly` until async `SET` completes and wakes flush.
    #[tokio::test]
    async fn l2_unsynced_defers_dirty_deltas_until_async_set_wakes_worker() {
        let set_started = Arc::new(Notify::new());
        let set_gate = Arc::new(Notify::new());
        let l2 = ArcMockL2Backend::with_set_gate(Arc::clone(&set_started), Arc::clone(&set_gate));
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(5),
            ],
            (0, 0),
        );
        let tenant = Uuid::now_v7();
        cache.put_available(tenant, Decimal::from(600));
        set_started.notified().await;

        cache.reserve(tenant, Decimal::from(5));
        assert_eq!(
            cache.inner.flush_all_pending_to_redis().await,
            FlushOutcome::DeferredOnly
        );
        assert_eq!(cache.inner.pending_delta(tenant), -5_000_000);

        // Release async SET (high tier: 600 >= 500 -> TTL 600s); worker wakes and flushes -5.
        set_gate.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cache.inner.pending_delta(tenant), 0);
        let l2_key = cache.inner.redis_key(tenant);
        let (l2_micros, _, l2_ttl) = l2.get_entry(&l2_key).expect("l2 entry synced and adjusted");
        assert_eq!(micros_to_decimal(l2_micros), Decimal::from(595));
        assert_eq!(l2_ttl, 600);
    }

    /// `put_warm_balances` writes L1 + async L2 directly without extra L3 queries and never
    /// overwrites tenants already touched by hot traffic or `bal_inv`.
    #[tokio::test]
    async fn put_warm_balances_skips_hot_and_invalidated_tenants_with_zero_l3_calls() {
        let l2 = ArcMockL2Backend::new();
        let l3_calls = Arc::new(AtomicU64::new(0));
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(5),
            ],
            (500, 500),
        )
        .with_l3_fetcher({
            let l3_calls = Arc::clone(&l3_calls);
            move |_tid| {
                let l3_calls = Arc::clone(&l3_calls);
                async move {
                    l3_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Decimal::from(999))
                }
            }
        });

        let hot_tenant = Uuid::now_v7();
        let invalidated_tenant = Uuid::now_v7();
        let cold_high_tenant = Uuid::now_v7();
        let cold_low_tenant = Uuid::now_v7();

        cache.put_available(hot_tenant, Decimal::from(77));
        cache.apply_invalidation_payload(&invalidated_tenant.to_string());

        let installed = cache.put_warm_balances(vec![
            (hot_tenant, Decimal::from(1000)),
            (invalidated_tenant, Decimal::from(1000)),
            (cold_high_tenant, Decimal::from(800)),
            (cold_low_tenant, Decimal::from(20)),
        ]);
        assert_eq!(installed, 2);

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(l3_calls.load(Ordering::SeqCst), 0);

        let (hot_bal, _) = cache
            .get_available(hot_tenant)
            .await
            .expect("hot untouched");
        assert_eq!(hot_bal, Decimal::from(77));
        assert!(
            cache.inner.l1.get(&invalidated_tenant).is_none(),
            "invalidated tenant must not be overwritten by stale warmup row"
        );
        let (high_bal, _) = cache
            .get_available(cold_high_tenant)
            .await
            .expect("warm high");
        assert_eq!(high_bal, Decimal::from(800));
        let (low_bal, _) = cache
            .get_available(cold_low_tenant)
            .await
            .expect("warm low");
        assert_eq!(low_bal, Decimal::from(20));

        let (_, _, high_ttl) = l2
            .get_entry(&cache.inner.redis_key(cold_high_tenant))
            .expect("high l2 synced");
        let (_, _, low_ttl) = l2
            .get_entry(&cache.inner.redis_key(cold_low_tenant))
            .expect("low l2 synced");
        assert_eq!(high_ttl, 600);
        assert_eq!(low_ttl, 10);
    }

    #[tokio::test]
    async fn idle_refresh_skips_hot_or_pending_tenant_without_touching_l1_or_l2() {
        let l2 = ArcMockL2Backend::new();
        let cfg = BalanceCacheConfig {
            high_balance_l1_ttl: Duration::from_secs(120),
            high_balance_l2_ttl_secs: 600,
            ..BalanceCacheConfig::default()
        };
        let cache = mock_l2_cache(Arc::clone(&l2), &cfg, [Duration::from_millis(5); 3], (0, 0));
        let tenant = Uuid::now_v7();
        cache.put_available(tenant, Decimal::from(1000));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let set_calls_before = l2.set_calls();

        cache.reserve(tenant, Decimal::from(50));
        let fence = cache.snapshot_idle_refresh_fence();
        let stats = cache
            .refresh_idle_balances(fence, vec![(tenant, Decimal::from(1000))])
            .await;

        assert_eq!(stats.skipped_hot_or_pending, 1);
        assert_eq!(stats.filled_from_l2, 0);
        assert_eq!(stats.installed_from_l3, 0);
        assert_eq!(l2.set_calls(), set_calls_before);
        assert_eq!(l2.set_nx_calls(), 0);
        let (bal, _) = cache.get_available(tenant).await.expect("l1 hit");
        assert_eq!(bal, Decimal::from(950));
    }

    #[tokio::test]
    async fn idle_refresh_aborts_l2_overwrite_on_concurrent_reserve_and_flush() {
        let get_started = Arc::new(Notify::new());
        let get_gate = Arc::new(Notify::new());
        let l2 = ArcMockL2Backend::with_get_gate(Arc::clone(&get_started), Arc::clone(&get_gate));
        let cfg = BalanceCacheConfig {
            l1_ttl: Duration::from_millis(100),
            high_balance_l1_ttl: Duration::from_millis(800),
            high_balance_l2_ttl_secs: 600,
            ..BalanceCacheConfig::default()
        };
        let cache = mock_l2_cache(Arc::clone(&l2), &cfg, [Duration::from_millis(5); 3], (0, 0));
        let tenant = Uuid::now_v7();
        cache.put_available(tenant, Decimal::from(1000));
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(
            cache.inner.l1.get(&tenant).is_some(),
            "L1 slot must still be alive past half-life"
        );

        let fence = cache.snapshot_idle_refresh_fence();
        let cache_bg = cache.clone();
        let handle = tokio::spawn(async move {
            cache_bg
                .refresh_idle_balances(fence, vec![(tenant, Decimal::from(1000))])
                .await
        });

        tokio::time::timeout(Duration::from_secs(3), get_started.notified())
            .await
            .expect("get_balance should start");
        cache.reserve(tenant, Decimal::from(50));
        let _ = cache.inner.flush_all_pending_to_redis().await;
        assert_eq!(cache.inner.pending_delta(tenant), 0);

        get_gate.notify_one();
        let stats = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("idle refresh should complete")
            .expect("join ok");
        assert_eq!(stats.skipped_hot_or_pending, 1);
        assert_eq!(stats.filled_from_l2, 0);
        let (bal, _) = cache.get_available(tenant).await.expect("l1 hit");
        assert_eq!(bal, Decimal::from(950));
    }

    #[tokio::test]
    async fn idle_refresh_rejects_fenced_epoch_after_invalidation() {
        let l2 = ArcMockL2Backend::new();
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [Duration::from_millis(5); 3],
            (0, 0),
        );
        let tenant = Uuid::now_v7();
        let fence = cache.snapshot_idle_refresh_fence();
        cache.apply_invalidation_payload(&tenant.to_string());

        let stats = cache
            .refresh_idle_balances(fence, vec![(tenant, Decimal::from(1000))])
            .await;
        assert_eq!(stats.skipped_fenced, 1);
        assert_eq!(stats.installed_from_l3, 0);
        assert!(cache.inner.l1.get(&tenant).is_none());
        assert_eq!(l2.set_nx_calls(), 0);
    }

    #[tokio::test]
    async fn idle_refresh_prefers_readonly_l2_and_nx_conflict_aligns_and_flushes_pending_delta() {
        let l2_readonly = ArcMockL2Backend::new();
        let cache_a = mock_l2_cache(
            Arc::clone(&l2_readonly),
            &BalanceCacheConfig::default(),
            [Duration::from_millis(5); 3],
            (0, 0),
        );
        let tenant_a = Uuid::now_v7();
        let low_tenant = Uuid::now_v7();
        l2_readonly.seed_entry(
            cache_a.inner.redis_key(tenant_a),
            decimal_to_micros(Decimal::from(800)),
            42,
            600,
        );
        let fence_a = cache_a.snapshot_idle_refresh_fence();
        let stats_a = cache_a
            .refresh_idle_balances(
                fence_a,
                vec![
                    (tenant_a, Decimal::from(1000)),
                    (low_tenant, Decimal::from(100)),
                ],
            )
            .await;
        assert_eq!(stats_a.filled_from_l2, 1);
        assert_eq!(stats_a.skipped_low_tier, 1);
        assert_eq!(l2_readonly.set_calls(), 0);
        assert_eq!(l2_readonly.set_nx_calls(), 0);
        let (bal_a, _) = cache_a.get_available(tenant_a).await.expect("l1 hit");
        assert_eq!(bal_a, Decimal::from(800));
        let (l2_m, _, _) = l2_readonly
            .get_entry(&cache_a.inner.redis_key(tenant_a))
            .expect("l2 preserved");
        assert_eq!(l2_m, decimal_to_micros(Decimal::from(800)));

        let nx_started = Arc::new(Notify::new());
        let nx_gate = Arc::new(Notify::new());
        let l2_race =
            ArcMockL2Backend::with_set_nx_gate(Arc::clone(&nx_started), Arc::clone(&nx_gate));
        let cache_b = mock_l2_cache(
            Arc::clone(&l2_race),
            &BalanceCacheConfig::default(),
            [Duration::from_millis(5); 3],
            (0, 0),
        );
        let tenant_b = Uuid::now_v7();
        let fence_b = cache_b.snapshot_idle_refresh_fence();
        let cache_b_bg = cache_b.clone();
        let handle = tokio::spawn(async move {
            cache_b_bg
                .refresh_idle_balances(fence_b, vec![(tenant_b, Decimal::from(1000))])
                .await
        });

        nx_started.notified().await;
        l2_race.seed_entry(
            cache_b.inner.redis_key(tenant_b),
            decimal_to_micros(Decimal::from(800)),
            999,
            600,
        );
        cache_b.reserve(tenant_b, Decimal::from(50));
        nx_gate.notify_one();

        let stats_b = handle.await.expect("join ok");
        assert_eq!(stats_b.installed_from_l3, 1);
        assert_eq!(l2_race.set_nx_calls(), 1);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let (bal_b, _) = cache_b.get_available(tenant_b).await.expect("l1 hit");
        assert_eq!(bal_b, Decimal::from(750));
        let (l2_b_micros, _, _) = l2_race
            .get_entry(&cache_b.inner.redis_key(tenant_b))
            .expect("l2 aligned");
        assert_eq!(l2_b_micros, decimal_to_micros(Decimal::from(750)));
    }

    #[tokio::test]
    async fn dual_tier_queues_throttle_high_tier_isolate_low_tier_and_demote_or_shutdown_flushes() {
        let l2 = ArcMockL2Backend::new();
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [Duration::from_millis(5); 3],
            (0, 0),
        );
        let high_still = Uuid::now_v7();
        let high_demote = Uuid::now_v7();
        let low_tenant = Uuid::now_v7();

        cache.put_available(high_still, Decimal::from(1_000));
        cache.put_available(high_demote, Decimal::from(515));
        cache.put_available(low_tenant, Decimal::from(100));
        tokio::time::sleep(Duration::from_millis(20)).await;

        let est_small = Decimal::from(1);
        let req_small = required_available(est_small);

        // First high-tier reserve executes initial flush and starts the 250ms high-tier window.
        assert!(matches!(
            cache.try_reserve_l1(high_still, req_small, est_small),
            L1ReserveOutcome::Allowed { .. }
        ));
        tokio::time::sleep(Duration::from_millis(15)).await;
        let (batches_after_first, _) = l2.adjust_counts();
        assert_eq!(batches_after_first, 1);

        // Continuous high-tier reserves stay buffered across 100ms (< 250ms), while low-tier flushes at 25ms
        // WITHOUT prematurely flushing high-tier deltas.
        for _ in 0..10 {
            assert!(matches!(
                cache.try_reserve_l1(high_still, req_small, est_small),
                L1ReserveOutcome::Allowed { .. }
            ));
        }
        assert!(matches!(
            cache.try_reserve_l1(high_demote, Decimal::from(11), Decimal::from(10)),
            L1ReserveOutcome::Allowed { .. }
        ));
        assert!(matches!(
            cache.try_reserve_l1(low_tenant, req_small, est_small),
            L1ReserveOutcome::Allowed { .. }
        ));
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(
            cache.inner.pending_delta(low_tenant),
            0,
            "low-tier delta must flush within 25ms window"
        );
        assert_eq!(
            cache.inner.pending_delta(high_still),
            -10_000_000,
            "high-tier delta must remain throttled inside 250ms window despite low-tier wake"
        );
        assert_eq!(cache.inner.pending_delta(high_demote), -10_000_000);

        // Crossing below 500 yuan demotes `high_demote` (505 -> 495) and triggers urgent flush immediately
        // while `high_still` stays buffered in the high-tier queue.
        assert_eq!(
            cache.try_reserve_l1(high_demote, Decimal::from(11), Decimal::from(10)),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: true
            }
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            cache.inner.pending_delta(high_demote),
            0,
            "demotion below threshold must flush urgently without waiting 250ms"
        );
        let (demote_l2, _, _) = l2
            .get_entry(&cache.inner.redis_key(high_demote))
            .expect("demoted l2");
        assert_eq!(micros_to_decimal(demote_l2), Decimal::from(495));
        assert_eq!(
            cache.inner.pending_delta(high_still),
            -10_000_000,
            "demotion flush of another tenant must not flush remaining high-tier queue"
        );

        // Graceful shutdown flush immediately writes remaining high-tier pending deltas.
        cache.flush_on_shutdown(Duration::from_secs(1)).await;
        assert_eq!(cache.inner.pending_delta(high_still), 0);
        let (high_l2, _, _) = l2
            .get_entry(&cache.inner.redis_key(high_still))
            .expect("high_still l2");
        assert_eq!(micros_to_decimal(high_l2), Decimal::from(989));
    }

    #[tokio::test]
    async fn concurrent_demotion_and_invalidation_never_resurrects_stale_slot_or_splits_accounting()
    {
        let l2 = ArcMockL2Backend::new();
        let cache = mock_l2_cache(
            Arc::clone(&l2),
            &BalanceCacheConfig::default(),
            [Duration::from_millis(5); 3],
            (0, 0),
        );
        let tenant = Uuid::now_v7();
        cache.put_available(tenant, Decimal::from(510));
        let before_slot = cache.inner.l1.get(&tenant).expect("slot present");

        // Trigger demotion (510 -> 490) and confirm the exact same Arc is retained in L1.
        assert_eq!(
            cache.try_reserve_l1(tenant, Decimal::from(21), Decimal::from(20)),
            L1ReserveOutcome::Allowed {
                needs_soft_refresh: true
            }
        );
        let after_slot = cache.inner.l1.get(&tenant).expect("slot retained");
        assert!(
            Arc::ptr_eq(&before_slot, &after_slot),
            "demotion must re-insert the same Arc<L1BalanceSlot> instead of cloning"
        );
        assert!(!after_slot.high_tier.load(Ordering::Acquire));

        // Concurrent invalidation must keep the slot evicted cleanly.
        cache.apply_invalidation_payload(&tenant.to_string());
        assert!(cache.inner.l1.get(&tenant).is_none());
    }
}
