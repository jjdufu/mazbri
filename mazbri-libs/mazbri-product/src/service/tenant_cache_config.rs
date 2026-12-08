//! Unified `cache_configs` snapshot SWR (Stale-While-Revalidate) detached singleflight engine.
//!
//! `cache_configs` lives in `mazbri_cache` (separate from the platform DB). This module provides a
//! single authoritative per-tenant snapshot cache with bounded SWR, detached singleflight
//! coalescing, `slot_id` guarded cleanup, error cooldowns, and O(1) / per-tenant soft invalidation.

use super::core::JitteredTtlExpiry;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{Instrument as _, error, warn};
use uuid::Uuid;

const BASE_TTL: Duration = Duration::from_secs(30);
const MAX_STALE_WINDOW: Duration = Duration::from_secs(300);
const COLD_WAIT_BUDGET: Duration = Duration::from_millis(150);
const BG_FETCH_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const TRANSIENT_ERROR_COOLDOWN: Duration = Duration::from_secs(2);
const INVALID_DATA_COOLDOWN: Duration = Duration::from_secs(30);

/// Read-only shared snapshot of a tenant's `cache_configs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantCacheConfigSnapshot {
    pub enabled: bool,
    pub tenant_isolated: bool,
    pub api_ttl: Arc<HashMap<String, u64>>,
}

impl Default for TenantCacheConfigSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            tenant_isolated: true,
            api_ttl: Arc::new(HashMap::new()),
        }
    }
}

#[derive(Debug)]
pub(crate) enum CacheConfigFetchError {
    Transient(String),
    InvalidData(String),
}

type FetchFuture =
    Pin<Box<dyn Future<Output = Result<TenantCacheConfigSnapshot, CacheConfigFetchError>> + Send>>;

pub(crate) trait CacheConfigFetcher: Send + Sync {
    fn fetch(&self, tenant_id: Uuid) -> FetchFuture;
}

struct PgCacheConfigFetcher {
    pool: PgPool,
}

impl CacheConfigFetcher for PgCacheConfigFetcher {
    fn fetch(&self, tenant_id: Uuid) -> FetchFuture {
        let pool = self.pool.clone();
        Box::pin(async move { fetch_snapshot_from_db(&pool, tenant_id).await })
    }
}

fn parse_api_ttl(
    raw: Option<serde_json::Value>,
) -> Result<HashMap<String, u64>, CacheConfigFetchError> {
    match raw {
        None | Some(serde_json::Value::Null) => Ok(HashMap::new()),
        Some(value) => serde_json::from_value::<HashMap<String, u64>>(value).map_err(|err| {
            CacheConfigFetchError::InvalidData(format!("invalid cache_configs.api_ttl JSON: {err}"))
        }),
    }
}

async fn fetch_snapshot_from_db(
    pool: &PgPool,
    tenant_id: Uuid,
) -> Result<TenantCacheConfigSnapshot, CacheConfigFetchError> {
    let row = sqlx::query(
        "SELECT enabled, tenant_isolated, api_ttl FROM cache_configs WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .map_err(|err| CacheConfigFetchError::Transient(err.to_string()))?;

    let Some(row) = row else {
        return Ok(TenantCacheConfigSnapshot::default());
    };

    let enabled = row.try_get::<bool, _>("enabled").map_err(|err| {
        CacheConfigFetchError::InvalidData(format!("invalid cache_configs.enabled column: {err}"))
    })?;
    let tenant_isolated = row.try_get::<bool, _>("tenant_isolated").map_err(|err| {
        CacheConfigFetchError::InvalidData(format!(
            "invalid cache_configs.tenant_isolated column: {err}"
        ))
    })?;
    let raw_api_ttl = row
        .try_get::<Option<serde_json::Value>, _>("api_ttl")
        .map_err(|err| {
            CacheConfigFetchError::InvalidData(format!(
                "invalid cache_configs.api_ttl column: {err}"
            ))
        })?;
    let api_ttl = parse_api_ttl(raw_api_ttl)?;

    Ok(TenantCacheConfigSnapshot {
        enabled,
        tenant_isolated,
        api_ttl: Arc::new(api_ttl),
    })
}

#[derive(Clone)]
struct CachedEntry<T> {
    value: T,
    refreshed_at: Instant,
    ttl: Duration,
    epoch: u64,
    force_stale: bool,
}

struct InflightSlot {
    slot_id: u64,
    soft_invalidated: bool,
    rx: watch::Receiver<Option<Result<TenantCacheConfigSnapshot, String>>>,
}

#[derive(Clone, Copy)]
struct LookupTimings {
    base_ttl: Duration,
    max_stale_window: Duration,
    cold_wait_budget: Duration,
    bg_fetch_hard_timeout: Duration,
    transient_error_cooldown: Duration,
    invalid_data_cooldown: Duration,
}

impl Default for LookupTimings {
    fn default() -> Self {
        Self {
            base_ttl: BASE_TTL,
            max_stale_window: MAX_STALE_WINDOW,
            cold_wait_budget: COLD_WAIT_BUDGET,
            bg_fetch_hard_timeout: BG_FETCH_HARD_TIMEOUT,
            transient_error_cooldown: TRANSIENT_ERROR_COOLDOWN,
            invalid_data_cooldown: INVALID_DATA_COOLDOWN,
        }
    }
}

struct LookupInner {
    fetcher: Option<Arc<dyn CacheConfigFetcher>>,
    entries: moka::sync::Cache<Uuid, CachedEntry<TenantCacheConfigSnapshot>>,
    cooldown_until: moka::sync::Cache<Uuid, Instant>,
    inflight: Mutex<HashMap<Uuid, InflightSlot>>,
    global_epoch: AtomicU64,
    next_slot_id: AtomicU64,
    jitter: JitteredTtlExpiry,
    timings: LookupTimings,
}

struct CleanupGuard {
    inner: Arc<LookupInner>,
    tenant_id: Uuid,
    slot_id: u64,
    tx: watch::Sender<Option<Result<TenantCacheConfigSnapshot, String>>>,
    sent: bool,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.tenant_id)
                .is_some_and(|slot| slot.slot_id == self.slot_id)
            {
                map.remove(&self.tenant_id);
            }
        }
        if !self.sent {
            let _ = self.tx.send(Some(Err("cancelled".to_string())));
        }
    }
}

/// Unified per-tenant `cache_configs` snapshot lookup with bounded SWR and detached singleflight.
pub(crate) struct TenantCacheConfigLookup {
    inner: Arc<LookupInner>,
}

impl TenantCacheConfigLookup {
    pub(crate) fn new(cache_db: Option<PgPool>) -> Self {
        let fetcher = cache_db.map(|pool| {
            let pg: Arc<dyn CacheConfigFetcher> = Arc::new(PgCacheConfigFetcher { pool });
            pg
        });
        Self::with_fetcher_and_timings(fetcher, LookupTimings::default())
    }

    fn with_fetcher_and_timings(
        fetcher: Option<Arc<dyn CacheConfigFetcher>>,
        timings: LookupTimings,
    ) -> Self {
        Self {
            inner: Arc::new(LookupInner {
                fetcher,
                entries: moka::sync::Cache::builder().max_capacity(10_000).build(),
                cooldown_until: moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_idle(Duration::from_secs(60))
                    .build(),
                inflight: Mutex::new(HashMap::new()),
                global_epoch: AtomicU64::new(1),
                next_slot_id: AtomicU64::new(1),
                jitter: JitteredTtlExpiry::new(timings.base_ttl),
                timings,
            }),
        }
    }

    /// O(1) lock-free soft invalidation across all tenants.
    pub(crate) fn mark_all_stale(&self) {
        self.inner.global_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Per-tenant soft invalidation without affecting other tenants.
    pub(crate) fn mark_tenant_stale(&self, tenant_id: Uuid) {
        let mut map = self
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = map.get_mut(&tenant_id) {
            slot.soft_invalidated = true;
        }
        if let Some(mut entry) = self.inner.entries.get(&tenant_id) {
            entry.force_stale = true;
            self.inner.entries.insert(tenant_id, entry);
        }
    }

    /// Resolve a tenant's cache configuration snapshot with bounded SWR and detached singleflight.
    pub(crate) async fn get(&self, tenant_id: Uuid) -> TenantCacheConfigSnapshot {
        if self.inner.fetcher.is_none() {
            return TenantCacheConfigSnapshot::default();
        }

        let current_epoch = self.inner.global_epoch.load(Ordering::Acquire);
        if let Some(entry) = self.inner.entries.get(&tenant_id) {
            let soft_invalidated = entry.force_stale || entry.epoch < current_epoch;
            let elapsed = entry.refreshed_at.elapsed();
            if !soft_invalidated && elapsed < entry.ttl {
                return entry.value;
            }
            let within_stale_window = elapsed < entry.ttl + self.inner.timings.max_stale_window;
            let shared_namespace_soft_invalidated =
                soft_invalidated && !entry.value.tenant_isolated;
            if within_stale_window && !shared_namespace_soft_invalidated {
                let in_cooldown = self
                    .inner
                    .cooldown_until
                    .get(&tenant_id)
                    .is_some_and(|until| Instant::now() < until);
                if !in_cooldown {
                    let _ = self.spawn_refresh_singleflight(tenant_id);
                }
                return entry.value;
            }
        }

        if self
            .inner
            .cooldown_until
            .get(&tenant_id)
            .is_some_and(|until| Instant::now() < until)
        {
            return TenantCacheConfigSnapshot::default();
        }

        let mut rx = self.spawn_refresh_singleflight(tenant_id);
        match tokio::time::timeout(
            self.inner.timings.cold_wait_budget,
            rx.wait_for(Option::is_some),
        )
        .await
        {
            Ok(Ok(result)) => match result.as_ref() {
                Some(Ok(snapshot)) => snapshot.clone(),
                _ => TenantCacheConfigSnapshot::default(),
            },
            Ok(Err(_)) | Err(_) => TenantCacheConfigSnapshot::default(),
        }
    }

    fn spawn_refresh_singleflight(
        &self,
        tenant_id: Uuid,
    ) -> watch::Receiver<Option<Result<TenantCacheConfigSnapshot, String>>> {
        let Some(fetcher) = self.inner.fetcher.clone() else {
            let (_tx, rx) = watch::channel(Some(Ok(TenantCacheConfigSnapshot::default())));
            return rx;
        };

        let (slot_id, captured_epoch, tx, rx) = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(&tenant_id) {
                return existing.rx.clone();
            }
            let slot_id = self.inner.next_slot_id.fetch_add(1, Ordering::Relaxed);
            let captured_epoch = self.inner.global_epoch.load(Ordering::Acquire);
            let (tx, rx) = watch::channel(None);
            map.insert(
                tenant_id,
                InflightSlot {
                    slot_id,
                    soft_invalidated: false,
                    rx: rx.clone(),
                },
            );
            (slot_id, captured_epoch, tx, rx)
        };

        let guard = CleanupGuard {
            inner: Arc::clone(&self.inner),
            tenant_id,
            slot_id,
            tx,
            sent: false,
        };
        let bg_timeout = self.inner.timings.bg_fetch_hard_timeout;
        let span = tracing::info_span!(
            parent: None,
            "cache.config_lookup",
            tenant_id = %tenant_id
        );

        tokio::spawn(
            run_cache_config_refresh_task(
                guard,
                fetcher,
                tenant_id,
                slot_id,
                captured_epoch,
                bg_timeout,
            )
            .instrument(span),
        );

        rx
    }
}

async fn run_cache_config_refresh_task(
    mut guard: CleanupGuard,
    fetcher: Arc<dyn CacheConfigFetcher>,
    tenant_id: Uuid,
    slot_id: u64,
    captured_epoch: u64,
    bg_timeout: Duration,
) {
    match tokio::time::timeout(bg_timeout, fetcher.fetch(tenant_id)).await {
        Ok(Ok(value)) => {
            let mut written = false;
            {
                let mut map = guard
                    .inner
                    .inflight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = map.get(&tenant_id)
                    && slot.slot_id == slot_id
                {
                    let slot_soft_invalidated = slot.soft_invalidated;
                    map.remove(&tenant_id);
                    let current_epoch = guard.inner.global_epoch.load(Ordering::Acquire);
                    let is_stale = slot_soft_invalidated || captured_epoch < current_epoch;
                    if guard
                        .inner
                        .entries
                        .get(&tenant_id)
                        .is_none_or(|entry| entry.epoch <= captured_epoch)
                    {
                        let ttl = guard.inner.jitter.compute_ttl(&tenant_id);
                        guard.inner.entries.insert(
                            tenant_id,
                            CachedEntry {
                                value: value.clone(),
                                refreshed_at: Instant::now(),
                                ttl,
                                epoch: captured_epoch,
                                force_stale: is_stale,
                            },
                        );
                    }
                    guard.inner.cooldown_until.invalidate(&tenant_id);
                    written = true;
                }
            }
            guard.sent = true;
            if written {
                let _ = guard.tx.send(Some(Ok(value)));
            } else {
                let _ = guard.tx.send(Some(Err("evicted".to_string())));
            }
        }
        Ok(Err(CacheConfigFetchError::InvalidData(msg))) => {
            let cooldown = guard.inner.timings.invalid_data_cooldown;
            error!(
                tenant_id = %tenant_id,
                error = %msg,
                cooldown_secs = cooldown.as_secs(),
                "Invalid cache_configs payload; keeping existing snapshot and entering cooldown"
            );
            record_fetch_failure(&mut guard, tenant_id, slot_id, cooldown, msg);
        }
        Ok(Err(CacheConfigFetchError::Transient(msg))) => {
            let cooldown = guard.inner.timings.transient_error_cooldown;
            warn!(
                tenant_id = %tenant_id,
                error = %msg,
                cooldown_ms = cooldown.as_millis(),
                "cache_configs lookup failed; keeping existing snapshot and entering cooldown"
            );
            record_fetch_failure(&mut guard, tenant_id, slot_id, cooldown, msg);
        }
        Err(_elapsed) => {
            let cooldown = guard.inner.timings.transient_error_cooldown;
            let msg = format!(
                "cache_configs lookup timed out after {}ms",
                bg_timeout.as_millis()
            );
            warn!(
                tenant_id = %tenant_id,
                timeout_ms = bg_timeout.as_millis(),
                cooldown_ms = cooldown.as_millis(),
                "cache_configs lookup timed out; keeping existing snapshot and entering cooldown"
            );
            record_fetch_failure(&mut guard, tenant_id, slot_id, cooldown, msg);
        }
    }
}

fn record_fetch_failure(
    guard: &mut CleanupGuard,
    tenant_id: Uuid,
    slot_id: u64,
    cooldown: Duration,
    msg: String,
) {
    {
        let mut map = guard
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map
            .get(&tenant_id)
            .is_some_and(|slot| slot.slot_id == slot_id)
        {
            map.remove(&tenant_id);
            guard
                .inner
                .cooldown_until
                .insert(tenant_id, Instant::now() + cooldown);
        }
    }
    guard.sent = true;
    let _ = guard.tx.send(Some(Err(msg)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    struct FnFetcher<F> {
        f: F,
    }

    impl<F, Fut> CacheConfigFetcher for FnFetcher<F>
    where
        F: Fn(Uuid) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TenantCacheConfigSnapshot, CacheConfigFetchError>>
            + Send
            + 'static,
    {
        fn fetch(&self, tenant_id: Uuid) -> FetchFuture {
            Box::pin((self.f)(tenant_id))
        }
    }

    fn enabled_snapshot(isolated: bool, ttl_val: u64) -> TenantCacheConfigSnapshot {
        TenantCacheConfigSnapshot {
            enabled: true,
            tenant_isolated: isolated,
            api_ttl: Arc::new(HashMap::from([("/v1/query".to_string(), ttl_val)])),
        }
    }

    #[tokio::test]
    async fn no_cache_db_returns_default_without_writing_entries() {
        let lookup = TenantCacheConfigLookup::new(None);
        let tenant = Uuid::from_u128(1);
        let snap = lookup.get(tenant).await;
        assert!(!snap.enabled);
        assert!(snap.tenant_isolated);
        assert!(snap.api_ttl.is_empty());
        assert!(lookup.inner.entries.get(&tenant).is_none());
    }

    /// T1-1: Cold miss respects 150ms budget, coalesces 50 concurrent callers into 1 fetch,
    /// does not write negative cache on timeout, and warms cache when background fetch completes.
    #[tokio::test]
    async fn t1_1_cold_miss_budget_singleflight_and_background_backfill() {
        let gate = Arc::new(Notify::new());
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let gate = Arc::clone(&gate);
                let fetch_count = Arc::clone(&fetch_count);
                move |_tid| {
                    let gate = Arc::clone(&gate);
                    let fetch_count = Arc::clone(&fetch_count);
                    Box::pin(async move {
                        fetch_count.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok(enabled_snapshot(true, 60))
                    })
                }
            },
        });
        let lookup = Arc::new(TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(fetcher),
            LookupTimings {
                cold_wait_budget: Duration::from_millis(80),
                ..LookupTimings::default()
            },
        ));
        let tenant = Uuid::from_u128(101);

        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..50 {
            let lookup = Arc::clone(&lookup);
            handles.push(tokio::spawn(async move { lookup.get(tenant).await }));
        }
        for handle in handles {
            let snap = handle.await.expect("join");
            assert!(
                !snap.enabled,
                "timed-out cold callers must fail-open to default"
            );
        }
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "50 concurrent cold callers must return near wait budget, elapsed={:?}",
            started.elapsed()
        );
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert!(
            lookup.inner.entries.get(&tenant).is_none(),
            "cold timeout must not write negative cache"
        );

        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let warmed = lookup.get(tenant).await;
        assert!(warmed.enabled);
        assert_eq!(warmed.api_ttl.get("/v1/query"), Some(&60));
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
    }

    /// T1-2: SWR zero-wait refresh for isolated tenants, shared namespace protection on both
    /// single-tenant and global invalidation, and tenant isolation on `mark_tenant_stale`.
    #[tokio::test]
    async fn t1_2_swr_zero_wait_and_shared_namespace_guard() {
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let tenant_iso = Uuid::from_u128(201);
        let tenant_b = Uuid::from_u128(202);
        let tenant_shared = Uuid::from_u128(203);

        let fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let fetch_count = Arc::clone(&fetch_count);
                let release = Arc::clone(&release);
                move |tid| {
                    let fetch_count = Arc::clone(&fetch_count);
                    let release = Arc::clone(&release);
                    Box::pin(async move {
                        let n = fetch_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if tid == tenant_iso && n > 1 {
                            release.notified().await;
                            return Ok(enabled_snapshot(true, 120));
                        }
                        if tid == tenant_shared {
                            return Ok(enabled_snapshot(false, 90));
                        }
                        Ok(enabled_snapshot(true, 60))
                    })
                }
            },
        });

        let lookup = Arc::new(TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(fetcher),
            LookupTimings {
                cold_wait_budget: Duration::from_millis(80),
                ..LookupTimings::default()
            },
        ));

        // Warm isolated tenant and tenant_b.
        assert_eq!(
            lookup.get(tenant_iso).await.api_ttl.get("/v1/query"),
            Some(&60)
        );
        assert_eq!(
            lookup.get(tenant_b).await.api_ttl.get("/v1/query"),
            Some(&60)
        );
        let before_stale_a = fetch_count.load(Ordering::SeqCst);

        // mark_tenant_stale(A) must not affect tenant B.
        lookup.mark_tenant_stale(tenant_iso);
        let snap_b = lookup.get(tenant_b).await;
        assert_eq!(snap_b.api_ttl.get("/v1/query"), Some(&60));
        assert_eq!(fetch_count.load(Ordering::SeqCst), before_stale_a);

        // 50 concurrent calls to stale isolated tenant return stale value immediately with 1 bg fetch.
        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..50 {
            let lookup = Arc::clone(&lookup);
            handles.push(tokio::spawn(async move { lookup.get(tenant_iso).await }));
        }
        for handle in handles {
            let snap = handle.await.expect("join");
            assert_eq!(snap.api_ttl.get("/v1/query"), Some(&60));
        }
        assert!(started.elapsed() < Duration::from_millis(50));
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(fetch_count.load(Ordering::SeqCst), before_stale_a + 1);

        release.notify_waiters();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            lookup.get(tenant_iso).await.api_ttl.get("/v1/query"),
            Some(&120)
        );

        // Shared namespace (!tenant_isolated): soft invalidation (both single and global) must NOT serve stale.
        let shared_first = lookup.get(tenant_shared).await;
        assert!(!shared_first.tenant_isolated);
        let shared_fetches_before = fetch_count.load(Ordering::SeqCst);
        lookup.mark_tenant_stale(tenant_shared);
        let _ = lookup.get(tenant_shared).await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            shared_fetches_before + 1,
            "shared namespace must refetch synchronously after mark_tenant_stale"
        );
        lookup.mark_all_stale();
        let _ = lookup.get(tenant_shared).await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            shared_fetches_before + 2,
            "shared namespace must refetch synchronously after mark_all_stale"
        );
    }

    /// T1-3a: Cancellation safety, `slot_id` `CleanupGuard` safety, and SQL/JSON NULL `api_ttl`.
    #[tokio::test]
    async fn t1_3_cancel_safety_slot_guard_and_null_api_ttl() {
        assert_eq!(parse_api_ttl(None).expect("sql null"), HashMap::new());
        assert_eq!(
            parse_api_ttl(Some(serde_json::Value::Null)).expect("json null"),
            HashMap::new()
        );
        assert!(
            matches!(
                parse_api_ttl(Some(serde_json::json!(["bad"]))),
                Err(CacheConfigFetchError::InvalidData(_))
            ),
            "non-map JSON must fail with InvalidData"
        );

        // 1. Cancel first caller future -> background fetch still populates cache with fetch_count == 1.
        let gate = Arc::new(Notify::new());
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let gate = Arc::clone(&gate);
                let fetch_count = Arc::clone(&fetch_count);
                move |_tid| {
                    let gate = Arc::clone(&gate);
                    let fetch_count = Arc::clone(&fetch_count);
                    Box::pin(async move {
                        fetch_count.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok(enabled_snapshot(true, 77))
                    })
                }
            },
        });
        let lookup = Arc::new(TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(fetcher),
            LookupTimings::default(),
        ));
        let tenant = Uuid::from_u128(301);
        let fut = lookup.get(tenant);
        let _ = tokio::time::timeout(Duration::from_millis(20), fut).await;
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let populated = lookup.get(tenant).await;
        assert_eq!(populated.api_ttl.get("/v1/query"), Some(&77));
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);

        // 2. CleanupGuard does not delete a newer slot_id and wakes waiters on premature drop.
        let tenant_guard = Uuid::from_u128(302);
        let (tx_old, mut rx_old) = watch::channel(None);
        let (_tx_new, rx_new) = watch::channel(None);
        {
            let mut map = lookup
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.insert(
                tenant_guard,
                InflightSlot {
                    slot_id: 99,
                    soft_invalidated: false,
                    rx: rx_new,
                },
            );
        }
        {
            let _old_guard = CleanupGuard {
                inner: Arc::clone(&lookup.inner),
                tenant_id: tenant_guard,
                slot_id: 1,
                tx: tx_old,
                sent: false,
            };
        }
        assert!(
            rx_old
                .borrow_and_update()
                .as_ref()
                .is_some_and(Result::is_err),
            "unsent CleanupGuard drop must wake waiters with Err"
        );
        {
            let map = lookup
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(
                map.get(&tenant_guard).map(|s| s.slot_id),
                Some(99),
                "old CleanupGuard must not evict newer slot_id"
            );
        }
    }

    /// T1-3b: Hard timeout sets transient cooldown and `InvalidData` preserves snapshot with 30s cooldown.
    #[tokio::test]
    async fn t1_3_hard_timeout_and_invalid_data_cooldown() {
        let hanging_fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: |_tid| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(enabled_snapshot(true, 10))
                })
            },
        });
        let timeout_lookup = TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(hanging_fetcher),
            LookupTimings {
                cold_wait_budget: Duration::from_millis(30),
                bg_fetch_hard_timeout: Duration::from_millis(80),
                transient_error_cooldown: Duration::from_millis(200),
                ..LookupTimings::default()
            },
        );
        let t_timeout = Uuid::from_u128(303);
        let _ = timeout_lookup.get(t_timeout).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            timeout_lookup
                .inner
                .cooldown_until
                .get(&t_timeout)
                .is_some(),
            "hard timeout must set cooldown"
        );
        assert!(
            timeout_lookup
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&t_timeout)
                .is_none(),
            "hard timeout must remove inflight slot"
        );

        let mode = Arc::new(AtomicUsize::new(0));
        let invalid_fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let mode = Arc::clone(&mode);
                move |_tid| {
                    let mode = Arc::clone(&mode);
                    Box::pin(async move {
                        if mode.fetch_add(1, Ordering::SeqCst) == 0 {
                            Ok(enabled_snapshot(true, 45))
                        } else {
                            Err(CacheConfigFetchError::InvalidData(
                                "bad api_ttl".to_string(),
                            ))
                        }
                    })
                }
            },
        });
        let invalid_lookup = TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(invalid_fetcher),
            LookupTimings {
                invalid_data_cooldown: Duration::from_secs(30),
                ..LookupTimings::default()
            },
        );
        let t_invalid = Uuid::from_u128(304);
        assert_eq!(
            invalid_lookup.get(t_invalid).await.api_ttl.get("/v1/query"),
            Some(&45)
        );
        invalid_lookup.mark_tenant_stale(t_invalid);
        let stale_kept = invalid_lookup.get(t_invalid).await;
        assert_eq!(stale_kept.api_ttl.get("/v1/query"), Some(&45));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let cooldown = invalid_lookup
            .inner
            .cooldown_until
            .get(&t_invalid)
            .expect("invalid data cooldown");
        assert!(
            cooldown.saturating_duration_since(Instant::now()) > Duration::from_secs(20),
            "InvalidData must enter long cooldown (~30s)"
        );
        assert_eq!(
            invalid_lookup.get(t_invalid).await.api_ttl.get("/v1/query"),
            Some(&45),
            "InvalidData must preserve existing valid snapshot"
        );
    }

    /// T1-4: Error cooldown prevents DB hammer and recovers after cooldown, authoritative
    /// negative cache prevents repeated DB fetches, and in-flight soft invalidation keeps
    /// newly written entry soft-stale.
    #[tokio::test]
    async fn t1_4_cooldown_negative_cache_and_inflight_soft_invalidation() {
        // 1. Transient error cooldown + recovery.
        let calls = Arc::new(AtomicUsize::new(0));
        let fail_then_ok: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let calls = Arc::clone(&calls);
                move |_tid| {
                    let calls = Arc::clone(&calls);
                    Box::pin(async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Err(CacheConfigFetchError::Transient("db down".to_string()))
                        } else {
                            Ok(enabled_snapshot(true, 88))
                        }
                    })
                }
            },
        });
        let lookup = TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(fail_then_ok),
            LookupTimings {
                transient_error_cooldown: Duration::from_millis(80),
                ..LookupTimings::default()
            },
        );
        let t_err = Uuid::from_u128(401);
        assert!(!lookup.get(t_err).await.enabled);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // During cooldown, concurrent requests do not hit DB.
        assert!(!lookup.get(t_err).await.enabled);
        assert!(!lookup.get(t_err).await.enabled);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // After cooldown expires, recovery succeeds.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let recovered = lookup.get(t_err).await;
        assert!(recovered.enabled);
        assert_eq!(recovered.api_ttl.get("/v1/query"), Some(&88));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 2. Authoritative negative cache (no row / enabled=false) avoids repeated fetches.
        let neg_calls = Arc::new(AtomicUsize::new(0));
        let neg_fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let neg_calls = Arc::clone(&neg_calls);
                move |_tid| {
                    let neg_calls = Arc::clone(&neg_calls);
                    Box::pin(async move {
                        neg_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(TenantCacheConfigSnapshot::default())
                    })
                }
            },
        });
        let neg_lookup = TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(neg_fetcher),
            LookupTimings::default(),
        );
        let t_neg = Uuid::from_u128(402);
        assert!(!neg_lookup.get(t_neg).await.enabled);
        assert!(!neg_lookup.get(t_neg).await.enabled);
        assert!(!neg_lookup.get(t_neg).await.enabled);
        assert_eq!(neg_calls.load(Ordering::SeqCst), 1);
    }

    /// T1-4b: In-flight soft invalidation keeps newly written entry soft-stale.
    #[tokio::test]
    async fn t1_4_inflight_soft_invalidation_keeps_entry_stale() {
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let inflight_calls = Arc::new(AtomicUsize::new(0));
        let slow_fetcher: Arc<dyn CacheConfigFetcher> = Arc::new(FnFetcher {
            f: {
                let started = Arc::clone(&started);
                let gate = Arc::clone(&gate);
                let inflight_calls = Arc::clone(&inflight_calls);
                move |_tid| {
                    let started = Arc::clone(&started);
                    let gate = Arc::clone(&gate);
                    let inflight_calls = Arc::clone(&inflight_calls);
                    Box::pin(async move {
                        let n = inflight_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            started.notify_one();
                            gate.notified().await;
                            Ok(enabled_snapshot(true, 10))
                        } else {
                            Ok(enabled_snapshot(true, 20))
                        }
                    })
                }
            },
        });
        let slow_lookup = Arc::new(TenantCacheConfigLookup::with_fetcher_and_timings(
            Some(slow_fetcher),
            LookupTimings {
                cold_wait_budget: Duration::from_secs(1),
                ..LookupTimings::default()
            },
        ));
        let t_race = Uuid::from_u128(403);
        let task = {
            let slow_lookup = Arc::clone(&slow_lookup);
            tokio::spawn(async move { slow_lookup.get(t_race).await })
        };
        started.notified().await;
        slow_lookup.mark_tenant_stale(t_race);
        gate.notify_one();
        let first = task.await.expect("join");
        assert_eq!(first.api_ttl.get("/v1/query"), Some(&10));
        let cached_after = slow_lookup
            .inner
            .entries
            .get(&t_race)
            .expect("entry written");
        assert!(
            cached_after.force_stale,
            "entry written after in-flight mark_tenant_stale must remain soft-stale"
        );
        // Subsequent get triggers background refresh and eventually serves updated value 20.
        let _ = slow_lookup.get(t_race).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            slow_lookup.get(t_race).await.api_ttl.get("/v1/query"),
            Some(&20)
        );
    }
}
