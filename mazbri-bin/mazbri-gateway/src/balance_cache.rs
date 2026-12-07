//! 余额预检缓存：L1 本 Pod 原子槽位 + L2 Redis（后台微批 Pipeline + `EVALSHA` 共享微元定点数）+ L3 billing 权威读。
//!
//! 严格遵循单次预占 + 响应后差额结算（`reserve(estimated)` -> `settle(estimated, actual)` / `release(estimated)`）：
//! - 热路径 `reserve` / `settle` / `release` 纯内存 `AtomicI64` 完成（`0` 网络 IO），净增量累加进 `pending_l2_deltas`；
//! - 后台协程按 `25 ms` 窗口（或满 64 个租户）通过单条 Redis Pipeline + `EVALSHA` 同步 L2，保留既有 TTL 不续期，
//!   并将返回值对齐回对应租户 L1 槽位，确保每 `l2_ttl_secs` 强制回源 PG 权威账本；
//! - 管理面充值/调账通过 `{prefix}:billing:bal_inv` Pub/Sub 原子剔除目标租户 L1 槽位与待刷增量。

use dashmap::DashMap;
use mazbri_core::num::SaturatingFrom;
use mazbri_core::redis::RedisClient;
use moka::sync::Cache;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};
use uuid::Uuid;

const MICRO_SCALE: u32 = 6;
const MICRO_FACTOR_I128: i128 = 1_000_000;
const L3_RECHECK_MIN_INTERVAL: Duration = Duration::from_secs(1);
const L3_SINGLEFLIGHT_HARD_TIMEOUT: Duration = Duration::from_secs(5);
const L2_SINGLEFLIGHT_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const L2_FLUSH_WINDOW: Duration = Duration::from_millis(25);
const L2_FLUSH_ERROR_BACKOFF: Duration = Duration::from_millis(100);
const L2_FLUSH_BATCH_SIZE: usize = 64;

/// Atomically adjusts (`+refund` or `-debit`) an existing L2 Hash (`micros`, `l3_gen`) WITHOUT renewing its TTL.
/// Self-heals non-Hash legacy keys by deleting them and returning `false`.
/// When `current_l3_gen > slot_l3_gen`, real consumption (`delta < 0`) is still deducted from Redis's latest
/// authoritative value and returns `{new_micros, current_l3_gen}` to advance the local slot generation;
/// stale positive releases (`delta >= 0`) return `{cur_micros, current_l3_gen}` without over-crediting.
const ADJUST_LUA: &str = r"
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
";

/// Self-healing Hash read for L2 balance `(micros, l3_gen)`.
const GET_BALANCE_LUA: &str = r"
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
";

/// Atomically writes authoritative L3 balance Hash (`micros`, monotonic `l3_gen`) with TTL.
const SET_BALANCE_LUA: &str = r"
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
";

#[derive(Debug)]
struct L1BalanceSlot {
    micros: AtomicI64,
    last_l2_micros: AtomicI64,
    l3_gen: AtomicU64,
    epoch: u64,
}

#[derive(Debug, Default)]
struct PendingTenantDelta {
    delta: AtomicI64,
    queued: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
struct FlushedDeltaEntry {
    tenant_id: Uuid,
    delta: i64,
    epoch: Option<u64>,
    l3_gen: u64,
}

struct BalanceCacheInner {
    l1: Cache<Uuid, Arc<L1BalanceSlot>>,
    last_l3_fetch: Cache<Uuid, Instant>,
    l2_inflight: DashMap<Uuid, watch::Receiver<Option<bool>>>,
    l3_inflight: DashMap<Uuid, watch::Receiver<Option<Result<Decimal, String>>>>,
    pending_l2_deltas: DashMap<Uuid, PendingTenantDelta>,
    dirty_queue: Mutex<Vec<Uuid>>,
    tenant_epochs: DashMap<Uuid, u64>,
    next_epoch: AtomicU64,
    next_l3_gen: AtomicU64,
    global_min_epoch: AtomicU64,
    flush_wake_notify: Notify,
    flush_urgent_notify: Notify,
    redis: RedisClient,
    l2_ttl_secs: usize,
    enabled: bool,
}

#[derive(Debug, Clone)]
pub struct BalanceCacheConfig {
    pub enabled: bool,
    /// L1 内存 TTL
    pub l1_ttl: Duration,
    /// L2 Redis TTL（秒，Redis SET EX 最小 1，默认 10s）
    pub l2_ttl_secs: u64,
    pub l1_max_capacity: u64,
}

impl Default for BalanceCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            l1_ttl: Duration::from_millis(5000),
            l2_ttl_secs: 10,
            l1_max_capacity: 50_000,
        }
    }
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
        if let Some(slot) = self.l1.get(&tenant_id) {
            slot.micros.fetch_add(delta_micros, Ordering::AcqRel);
        }
        self.record_l2_delta_only(tenant_id, delta_micros);
    }

    fn record_l2_delta_only(&self, tenant_id: Uuid, delta_micros: i64) {
        if delta_micros == 0 {
            return;
        }
        let became_queued = if let Some(entry) = self.pending_l2_deltas.get(&tenant_id) {
            let prev = entry.delta.fetch_add(delta_micros, Ordering::SeqCst);
            prev.saturating_add(delta_micros) != 0 && !entry.queued.swap(true, Ordering::SeqCst)
        } else {
            let entry = self.pending_l2_deltas.entry(tenant_id).or_default();
            let prev = entry.delta.fetch_add(delta_micros, Ordering::SeqCst);
            prev.saturating_add(delta_micros) != 0 && !entry.queued.swap(true, Ordering::SeqCst)
        };
        if became_queued {
            let queue_len = {
                let mut q = self.dirty_queue.lock();
                q.push(tenant_id);
                q.len()
            };
            if queue_len >= L2_FLUSH_BATCH_SIZE {
                self.flush_urgent_notify.notify_one();
            } else {
                self.flush_wake_notify.notify_one();
            }
        }
    }

    fn requeue_failed_batch(&self, batch: &[FlushedDeltaEntry]) {
        let mut requeued = Vec::new();
        for item in batch {
            if item.delta == 0 || !self.is_epoch_current(item.tenant_id, item.epoch) {
                continue;
            }
            let became_queued = {
                let entry = self.pending_l2_deltas.entry(item.tenant_id).or_default();
                let prev = entry.delta.fetch_add(item.delta, Ordering::SeqCst);
                prev.saturating_add(item.delta) != 0 && !entry.queued.swap(true, Ordering::SeqCst)
            };
            if became_queued {
                requeued.push(item.tenant_id);
            }
        }
        if !requeued.is_empty() {
            let mut q = self.dirty_queue.lock();
            q.extend(requeued);
        }
    }

    fn drain_dirty_batches(&self) -> Vec<Vec<FlushedDeltaEntry>> {
        let dirty_ids = {
            let mut q = self.dirty_queue.lock();
            if q.is_empty() {
                return Vec::new();
            }
            std::mem::take(&mut *q)
        };
        let mut collected = Vec::with_capacity(dirty_ids.len());
        for tenant_id in dirty_ids {
            let Some(entry) = self.pending_l2_deltas.get(&tenant_id) else {
                continue;
            };
            entry.queued.store(false, Ordering::SeqCst);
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
        collected
            .chunks(L2_FLUSH_BATCH_SIZE)
            .map(<[FlushedDeltaEntry]>::to_vec)
            .collect()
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

    async fn flush_all_pending_to_redis(&self) -> bool {
        if !self.redis.has_active_connections() {
            return false;
        }
        let batches = self.drain_dirty_batches();
        if batches.is_empty() {
            return false;
        }
        let mut had_error = false;
        for batch in batches {
            let keys_and_args: Vec<(String, i64, u64)> = batch
                .iter()
                .map(|item| (self.redis_key(item.tenant_id), item.delta, item.l3_gen))
                .collect();
            match self
                .redis
                .evalsha_batch_opt_i64_u64(ADJUST_LUA, &keys_and_args)
                .await
            {
                Ok(results) => self.apply_l2_batch_results(&batch, results),
                Err(error) => {
                    had_error = true;
                    warn!(
                        batch_len = keys_and_args.len(),
                        error = %error,
                        "balance precheck redis batch evalsha failed; requeuing current-epoch deltas"
                    );
                    self.requeue_failed_batch(&batch);
                }
            }
        }
        had_error
    }
}

impl BalancePrecheckCache {
    #[must_use]
    pub fn new(redis: RedisClient, config: &BalanceCacheConfig) -> Self {
        let l1 = Cache::builder()
            .max_capacity(config.l1_max_capacity)
            .time_to_live(config.l1_ttl)
            .build();
        let last_l3_fetch = Cache::builder()
            .max_capacity(config.l1_max_capacity)
            .time_to_idle(Duration::from_secs(600))
            .build();
        let inner = Arc::new(BalanceCacheInner {
            l1,
            last_l3_fetch,
            l2_inflight: DashMap::new(),
            l3_inflight: DashMap::new(),
            pending_l2_deltas: DashMap::new(),
            dirty_queue: Mutex::new(Vec::new()),
            tenant_epochs: DashMap::new(),
            next_epoch: AtomicU64::new(1),
            next_l3_gen: AtomicU64::new(1),
            global_min_epoch: AtomicU64::new(0),
            flush_wake_notify: Notify::new(),
            flush_urgent_notify: Notify::new(),
            redis,
            l2_ttl_secs: usize::saturating_from(config.l2_ttl_secs.max(1)),
            enabled: config.enabled,
        });
        let cache = Self { inner };
        if cache.inner.enabled && tokio::runtime::Handle::try_current().is_ok() {
            cache.spawn_invalidation_subscriber();
            cache.spawn_l2_flush_worker();
        }
        cache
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
        if !self.inner.redis.has_active_connections() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let has_pending = !inner.dirty_queue.lock().is_empty();
                if !has_pending {
                    let wake = inner.flush_wake_notify.notified();
                    let urgent = inner.flush_urgent_notify.notified();
                    tokio::select! {
                        () = wake => {}
                        () = urgent => {}
                    }
                    let urgent_wait = inner.flush_urgent_notify.notified();
                    let need_window_wait = inner.dirty_queue.lock().len() < L2_FLUSH_BATCH_SIZE;
                    if need_window_wait {
                        tokio::select! {
                            () = tokio::time::sleep(L2_FLUSH_WINDOW) => {}
                            () = urgent_wait => {}
                        }
                    }
                }
                if inner.flush_all_pending_to_redis().await {
                    tokio::time::sleep(L2_FLUSH_ERROR_BACKOFF).await;
                }
            }
        });
    }

    /// Applies a `{prefix}:billing:bal_inv` Pub/Sub payload, atomically evicting target L1 slot & pending delta.
    pub fn apply_invalidation_payload(&self, payload: &str) {
        let trimmed = payload.trim();
        if trimmed == "*" {
            let barrier = self.inner.next_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            self.inner
                .global_min_epoch
                .store(barrier, Ordering::Release);
            self.inner.tenant_epochs.clear();
            self.inner.dirty_queue.lock().clear();
            self.inner.pending_l2_deltas.clear();
            self.inner.l1.invalidate_all();
            self.inner.last_l3_fetch.invalidate_all();
            return;
        }
        if let Ok(tenant_id) = Uuid::parse_str(trimmed) {
            let _ = self.inner.allocate_tenant_epoch(tenant_id);
            if let Some(entry) = self.inner.pending_l2_deltas.get(&tenant_id) {
                entry.delta.store(0, Ordering::SeqCst);
            }
            self.inner.l1.invalidate(&tenant_id);
            self.inner.last_l3_fetch.invalidate(&tenant_id);
            debug!(%tenant_id, "Evicted tenant L1 balance slot and pending L2 delta via Pub/Sub");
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

    fn spawn_l3_singleflight<F, Fut>(
        &self,
        tenant_id: Uuid,
        fetch: F,
    ) -> watch::Receiver<Option<Result<Decimal, String>>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        match self.inner.l3_inflight.entry(tenant_id) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let (tx, rx) = watch::channel(None);
                entry.insert(rx.clone());
                let cache = self.clone();
                tokio::spawn(async move {
                    struct CleanupGuard {
                        inner: Arc<BalanceCacheInner>,
                        tenant_id: Uuid,
                    }
                    impl Drop for CleanupGuard {
                        fn drop(&mut self) {
                            self.inner.l3_inflight.remove(&self.tenant_id);
                        }
                    }
                    let _guard = CleanupGuard {
                        inner: Arc::clone(&cache.inner),
                        tenant_id,
                    };
                    let outcome =
                        match tokio::time::timeout(L3_SINGLEFLIGHT_HARD_TIMEOUT, fetch()).await {
                            Ok(Ok(available)) => {
                                cache.put_available(tenant_id, available).await;
                                Ok(available)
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

    /// 触发非阻塞的后台单飞 L3 余额刷新（若该租户已有在途回源则直接复用，不阻塞调用方）。
    ///
    /// 用于 L1/L2 已判定余额不足且距上次权威回源超过 1s 的场景：立即向调用方返回 `402`，
    /// 同时后台单飞刷新 L1/L2，避免欠费洪峰每 1s 同步阻塞在 PG 回源与 500ms 超时上。
    pub fn trigger_l3_recheck_background<F, Fut>(&self, tenant_id: Uuid, fetch: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        let _ = self.spawn_l3_singleflight(tenant_id, fetch);
    }

    /// Singleflight L3 回源（后台 `tokio::spawn` 执行，不随调用方 500ms 超时取消）。
    ///
    /// 避免调用方 `tokio::time::timeout` 中断 `sqlx` 正在建立的 PG 连接导致连接池永远空池 + `TIME_WAIT` 雪崩：
    /// 调用方超时后可立即 fail-open 返回，后台任务继续把连接放回池并回填 L1/L2，后续请求立刻命中缓存。
    ///
    /// # Errors
    ///
    /// 当 L3 回源返回错误、超过 5s 硬上限或 singleflight 通道意外关闭时返回错误描述。
    pub async fn fetch_l3_singleflight<F, Fut>(
        &self,
        tenant_id: Uuid,
        fetch: F,
    ) -> Result<Decimal, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Decimal, String>> + Send + 'static,
    {
        let mut rx = self.spawn_l3_singleflight(tenant_id, fetch);
        match rx.wait_for(Option::is_some).await {
            Ok(guard) => guard
                .as_ref()
                .cloned()
                .unwrap_or_else(|| Err("l3 singleflight empty result".to_string())),
            Err(_) => Err("l3 singleflight channel closed".to_string()),
        }
    }

    /// 原子比较并扣减 L1 余额槽位（将只读检查与预扣合并为单次 `fetch_update` CAS，彻底消除并发超发）：
    /// - `Some(true)`：L1 命中且余额 `>= required`，已原子扣减 `estimated` 并排入 L2 增量队列；
    /// - `Some(false)`：L1 命中但余额不足（未扣减）；
    /// - `None`：L1 未命中（需回查 L2/L3）。
    #[must_use]
    pub fn try_reserve_l1(
        &self,
        tenant_id: Uuid,
        required: Decimal,
        estimated: Decimal,
    ) -> Option<bool> {
        if !self.inner.enabled {
            return None;
        }
        let slot = self.inner.l1.get(&tenant_id)?;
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
            Ok(_) => {
                if debit_micros > 0 {
                    self.inner.record_l2_delta_only(tenant_id, -debit_micros);
                }
                Some(true)
            }
            Err(_) => Some(false),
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
        if !self.inner.redis.has_active_connections() {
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
        let key = self.inner.redis_key(tenant_id);
        match self
            .inner
            .redis
            .eval_opt_i64_u64(GET_BALANCE_LUA, std::slice::from_ref(&key), &[])
            .await
        {
            Ok(Some((l2_micros, l3_gen))) => {
                let unflushed = self.inner.pending_delta(tenant_id);
                let effective_micros = l2_micros.saturating_add(unflushed);
                let epoch = self.inner.allocate_tenant_epoch(tenant_id);
                self.inner.l1.insert(
                    tenant_id,
                    Arc::new(L1BalanceSlot {
                        micros: AtomicI64::new(effective_micros),
                        last_l2_micros: AtomicI64::new(l2_micros),
                        l3_gen: AtomicU64::new(l3_gen),
                        epoch,
                    }),
                );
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

    /// Writes an authoritative L3 balance into L1 and L2 Hash (`micros`, `l3_gen`) with `EX l2_ttl_secs`.
    pub async fn put_available(&self, tenant_id: Uuid, available: Decimal) {
        if !self.inner.enabled {
            return;
        }
        let micros = decimal_to_micros(available);
        let local_gen = self.inner.allocate_l3_gen();
        let effective_gen = if self.inner.redis.has_active_connections() {
            let key = self.inner.redis_key(tenant_id);
            let args = [
                micros.to_string(),
                local_gen.to_string(),
                self.inner.l2_ttl_secs.to_string(),
            ];
            match self
                .inner
                .redis
                .eval_u64(SET_BALANCE_LUA, std::slice::from_ref(&key), &args)
                .await
            {
                Ok(redis_gen) => redis_gen.max(local_gen),
                Err(error) => {
                    warn!(%tenant_id, error = %error, "balance precheck redis hash set failed");
                    local_gen
                }
            }
        } else {
            local_gen
        };
        let epoch = self.inner.allocate_tenant_epoch(tenant_id);
        if let Some(entry) = self.inner.pending_l2_deltas.get(&tenant_id) {
            entry.delta.store(0, Ordering::SeqCst);
        }
        self.inner.l1.insert(
            tenant_id,
            Arc::new(L1BalanceSlot {
                micros: AtomicI64::new(micros),
                last_l2_micros: AtomicI64::new(micros),
                l3_gen: AtomicU64::new(effective_gen),
                epoch,
            }),
        );
        self.inner.last_l3_fetch.insert(tenant_id, Instant::now());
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

    fn disconnected_cache() -> BalancePrecheckCache {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").expect("parse redis url");
        BalancePrecheckCache::new(
            redis,
            &BalanceCacheConfig {
                enabled: true,
                l1_ttl: Duration::from_secs(5),
                l2_ttl_secs: 10,
                l1_max_capacity: 1000,
            },
        )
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
        cache
            .put_available(tenant_a, Decimal::from_str_exact("1.000000").unwrap())
            .await;
        cache
            .put_available(tenant_b, Decimal::from_str_exact("5.000000").unwrap())
            .await;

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
        let batches = cache.inner.drain_dirty_batches();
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
        cache
            .put_available(tenant, Decimal::from_str_exact("1.000000").unwrap())
            .await;

        // First local reserve (-0.10) drained for L2 flush.
        cache.reserve(tenant, Decimal::from_str_exact("0.100000").unwrap());
        let batches = cache.inner.drain_dirty_batches();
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
        let stale_batch = cache.inner.drain_dirty_batches();
        cache
            .put_available(tenant, Decimal::from_str_exact("10.000000").unwrap())
            .await;
        cache.inner.apply_l2_batch_results(
            &stale_batch[0],
            vec![Some((100_000, stale_batch[0][0].l3_gen))],
        );
        let (fresh, _) = cache.get_available(tenant).await.expect("hit fresh l1");
        assert_eq!(fresh, Decimal::from_str_exact("10.000000").unwrap());

        // When L2 TTL expires (`None`), current-epoch L1 slot is evicted to force L3 re-read.
        cache.reserve(tenant, Decimal::from_str_exact("0.100000").unwrap());
        let exp_batch = cache.inner.drain_dirty_batches();
        cache
            .inner
            .apply_l2_batch_results(&exp_batch[0], vec![None]);
        assert!(cache.get_available(tenant).await.is_none());
    }

    #[tokio::test]
    async fn atomic_try_reserve_l1_prevents_concurrent_overspend_and_requeue_preserves_deltas() {
        let cache = disconnected_cache();
        let tenant = Uuid::new_v4();
        cache
            .put_available(tenant, Decimal::from_str_exact("0.250000").unwrap())
            .await;
        let est = Decimal::from_str_exact("0.100000").unwrap();
        let req = required_available(est); // 0.11

        // 0.25 -> 0.15 (ok), 0.15 -> 0.05 (ok), 0.05 < 0.11 (rejected atomically!)
        assert_eq!(cache.try_reserve_l1(tenant, req, est), Some(true));
        assert_eq!(cache.try_reserve_l1(tenant, req, est), Some(true));
        assert_eq!(cache.try_reserve_l1(tenant, req, est), Some(false));
        let (remaining, _) = cache.get_available(tenant).await.expect("l1 hit");
        assert_eq!(remaining, Decimal::from_str_exact("0.050000").unwrap());

        // Disconnected flush must NOT lose pending deltas.
        assert!(!cache.inner.flush_all_pending_to_redis().await);
        assert_eq!(cache.inner.pending_delta(tenant), -200_000);

        // Simulated Redis error requeues current-epoch deltas back into pending + dirty_queue.
        let batches = cache.inner.drain_dirty_batches();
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
}
