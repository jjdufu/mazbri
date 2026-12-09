//! Whole-table active snapshot store for `mazbri_cache.cache_configs`.
//!
//! Hot-path reads are purely synchronous and lock-free via [`ArcSwap`].
//! Background refreshes are serialized with `refresh_lock` and coalesced via
//! `refresh_pending` (cleared after acquiring the lock and before executing SQL)
//! so concurrent invalidation notifications never drop changes.

use arc_swap::ArcSwap;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tracing::{error, warn};
use uuid::Uuid;

const REFRESH_HARD_TIMEOUT: Duration = Duration::from_secs(2);

const ACTIVE_CACHE_CONFIGS_SQL: &str = "SELECT tenant_id, enabled, tenant_isolated, api_ttl \
     FROM cache_configs \
     WHERE enabled = true";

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

#[derive(Debug, Clone)]
pub(crate) struct RawCacheConfigRow {
    pub(crate) tenant_id: Uuid,
    pub(crate) enabled: bool,
    pub(crate) tenant_isolated: bool,
    pub(crate) api_ttl: Option<serde_json::Value>,
}

type SnapshotFetchFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<Vec<RawCacheConfigRow>>> + Send>>;

pub(crate) trait CacheConfigSnapshotFetcher: Send + Sync {
    fn fetch_all(&self) -> SnapshotFetchFuture;
}

struct PgCacheConfigSnapshotFetcher {
    pool: PgPool,
}

impl CacheConfigSnapshotFetcher for PgCacheConfigSnapshotFetcher {
    fn fetch_all(&self) -> SnapshotFetchFuture {
        let pool = self.pool.clone();
        Box::pin(async move { fetch_active_rows_from_db(&pool).await })
    }
}

fn parse_api_ttl(raw: Option<serde_json::Value>) -> Result<HashMap<String, u64>, String> {
    match raw {
        None | Some(serde_json::Value::Null) => Ok(HashMap::new()),
        Some(value) => serde_json::from_value::<HashMap<String, u64>>(value)
            .map_err(|err| format!("invalid cache_configs.api_ttl JSON: {err}")),
    }
}

async fn fetch_active_rows_from_db(pool: &PgPool) -> anyhow::Result<Vec<RawCacheConfigRow>> {
    let rows = sqlx::query(ACTIVE_CACHE_CONFIGS_SQL)
        .fetch_all(pool)
        .await?;
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let tenant_id = match row.try_get::<Uuid, _>("tenant_id") {
            Ok(id) => id,
            Err(err) => {
                error!(
                    error = %err,
                    "Invalid cache_configs.tenant_id column; skipping dirty row"
                );
                continue;
            }
        };
        let enabled = match row.try_get::<bool, _>("enabled") {
            Ok(v) => v,
            Err(err) => {
                error!(
                    tenant_id = %tenant_id,
                    error = %err,
                    "Invalid cache_configs.enabled column; skipping dirty row"
                );
                continue;
            }
        };
        let tenant_isolated = match row.try_get::<bool, _>("tenant_isolated") {
            Ok(v) => v,
            Err(err) => {
                error!(
                    tenant_id = %tenant_id,
                    error = %err,
                    "Invalid cache_configs.tenant_isolated column; skipping dirty row"
                );
                continue;
            }
        };
        let api_ttl = match row.try_get::<Option<serde_json::Value>, _>("api_ttl") {
            Ok(v) => v,
            Err(err) => {
                error!(
                    tenant_id = %tenant_id,
                    error = %err,
                    "Invalid cache_configs.api_ttl column; skipping dirty row"
                );
                continue;
            }
        };
        parsed.push(RawCacheConfigRow {
            tenant_id,
            enabled,
            tenant_isolated,
            api_ttl,
        });
    }
    Ok(parsed)
}

fn build_snapshot_map(rows: Vec<RawCacheConfigRow>) -> HashMap<Uuid, TenantCacheConfigSnapshot> {
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        if !row.enabled {
            continue;
        }
        let api_ttl = match parse_api_ttl(row.api_ttl) {
            Ok(ttl) => ttl,
            Err(err) => {
                error!(
                    tenant_id = %row.tenant_id,
                    error = %err,
                    "Invalid cache_configs.api_ttl payload; skipping dirty row"
                );
                continue;
            }
        };
        map.insert(
            row.tenant_id,
            TenantCacheConfigSnapshot {
                enabled: true,
                tenant_isolated: row.tenant_isolated,
                api_ttl: Arc::new(api_ttl),
            },
        );
    }
    map
}

struct StoreInner {
    fetcher: Option<Arc<dyn CacheConfigSnapshotFetcher>>,
    snapshot: ArcSwap<HashMap<Uuid, TenantCacheConfigSnapshot>>,
    refresh_lock: Mutex<()>,
    refresh_pending: AtomicBool,
    refresh_notify: Notify,
    round_waiters: StdMutex<Vec<Arc<Notify>>>,
    hard_timeout: Duration,
}

impl StoreInner {
    fn take_round_waiters(&self) -> Vec<Arc<Notify>> {
        let mut waiters = self
            .round_waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *waiters)
    }

    async fn refresh_once_locked(&self) -> anyhow::Result<usize> {
        let Some(ref fetcher) = self.fetcher else {
            return Ok(0);
        };
        match tokio::time::timeout(self.hard_timeout, fetcher.fetch_all()).await {
            Ok(Ok(rows)) => {
                let map = build_snapshot_map(rows);
                let count = map.len();
                self.snapshot.store(Arc::new(map));
                Ok(count)
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Err(anyhow::anyhow!(
                "cache_configs snapshot refresh timed out after {}ms",
                self.hard_timeout.as_millis()
            )),
        }
    }

    async fn run_one_round_locked(&self) -> anyhow::Result<usize> {
        let waiters = self.take_round_waiters();
        let result = self.refresh_once_locked().await;
        self.refresh_notify.notify_waiters();
        for waiter in waiters {
            waiter.notify_one();
        }
        result
    }

    async fn drive_pending_refreshes(&self) {
        let _guard = self.refresh_lock.lock().await;
        while self.refresh_pending.swap(false, Ordering::AcqRel) {
            if let Err(err) = self.run_one_round_locked().await {
                warn!(
                    error = %err,
                    "cache_configs snapshot refresh failed; retaining previous snapshot"
                );
            }
        }
    }
}

/// Whole-table active `cache_configs` snapshot store with lock-free hot-path reads.
pub(crate) struct TenantCacheConfigStore {
    inner: Arc<StoreInner>,
}

impl TenantCacheConfigStore {
    pub(crate) fn new(cache_db: Option<PgPool>) -> Self {
        let fetcher = cache_db.map(|pool| {
            let pg: Arc<dyn CacheConfigSnapshotFetcher> =
                Arc::new(PgCacheConfigSnapshotFetcher { pool });
            pg
        });
        Self::with_fetcher_and_timeout(fetcher, REFRESH_HARD_TIMEOUT)
    }

    fn with_fetcher_and_timeout(
        fetcher: Option<Arc<dyn CacheConfigSnapshotFetcher>>,
        hard_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                fetcher,
                snapshot: ArcSwap::from_pointee(HashMap::new()),
                refresh_lock: Mutex::new(()),
                refresh_pending: AtomicBool::new(false),
                refresh_notify: Notify::new(),
                round_waiters: StdMutex::new(Vec::new()),
                hard_timeout,
            }),
        }
    }

    /// Synchronous lock-free lookup from the active `cache_configs` snapshot.
    pub(crate) fn get(&self, tenant_id: Uuid) -> TenantCacheConfigSnapshot {
        self.inner
            .snapshot
            .load()
            .get(&tenant_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Execute a whole-table active snapshot refresh and atomically swap the in-memory table.
    pub(crate) async fn refresh_all(&self) -> anyhow::Result<usize> {
        if self.inner.fetcher.is_none() {
            return Ok(0);
        }
        let _guard = self.inner.refresh_lock.lock().await;
        self.inner.refresh_pending.swap(false, Ordering::AcqRel);
        let mut last_result = self.inner.run_one_round_locked().await;
        while self.inner.refresh_pending.swap(false, Ordering::AcqRel) {
            last_result = self.inner.run_one_round_locked().await;
        }
        last_result
    }

    /// Coalesce and schedule a detached background snapshot refresh, returning a per-trigger
    /// completion notification handle.
    pub(crate) fn trigger_refresh(&self) -> Arc<Notify> {
        let done = Arc::new(Notify::new());
        if self.inner.fetcher.is_none() {
            done.notify_one();
            return done;
        }
        {
            let mut waiters = self
                .inner
                .round_waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            waiters.push(Arc::clone(&done));
        }
        if !self.inner.refresh_pending.swap(true, Ordering::AcqRel) {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                inner.drive_pending_refreshes().await;
            });
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FnSnapshotFetcher<F> {
        f: F,
    }

    impl<F, Fut> CacheConfigSnapshotFetcher for FnSnapshotFetcher<F>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<Vec<RawCacheConfigRow>>> + Send + 'static,
    {
        fn fetch_all(&self) -> SnapshotFetchFuture {
            Box::pin((self.f)())
        }
    }

    #[tokio::test]
    async fn no_cache_db_and_empty_snapshot_return_default_with_zero_queries() {
        let store_none = TenantCacheConfigStore::new(None);
        let tenant = Uuid::from_u128(1);
        let snap = store_none.get(tenant);
        assert!(!snap.enabled);
        assert!(snap.tenant_isolated);
        assert!(snap.api_ttl.is_empty());
        assert_eq!(store_none.refresh_all().await.expect("noop refresh"), 0);

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&fetch_count);
        let fetcher: Arc<dyn CacheConfigSnapshotFetcher> = Arc::new(FnSnapshotFetcher {
            f: move || {
                count_clone.fetch_add(1, Ordering::SeqCst);
                async { Ok(Vec::new()) }
            },
        });
        let store_unloaded =
            TenantCacheConfigStore::with_fetcher_and_timeout(Some(fetcher), REFRESH_HARD_TIMEOUT);
        let initial = store_unloaded.get(tenant);
        assert!(!initial.enabled);
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            0,
            "hot-path get must never trigger DB queries"
        );
    }

    #[tokio::test]
    async fn refresh_all_loads_enabled_rows_only_and_isolates_dirty_api_ttl_rows() {
        let tenant_ok = Uuid::from_u128(10);
        let tenant_null_ttl = Uuid::from_u128(11);
        let tenant_disabled = Uuid::from_u128(12);
        let tenant_dirty = Uuid::from_u128(13);

        let fetcher: Arc<dyn CacheConfigSnapshotFetcher> = Arc::new(FnSnapshotFetcher {
            f: move || async move {
                Ok(vec![
                    RawCacheConfigRow {
                        tenant_id: tenant_ok,
                        enabled: true,
                        tenant_isolated: true,
                        api_ttl: Some(serde_json::json!({ "/v1/query": 60 })),
                    },
                    RawCacheConfigRow {
                        tenant_id: tenant_null_ttl,
                        enabled: true,
                        tenant_isolated: false,
                        api_ttl: Some(serde_json::Value::Null),
                    },
                    RawCacheConfigRow {
                        tenant_id: tenant_disabled,
                        enabled: false,
                        tenant_isolated: true,
                        api_ttl: Some(serde_json::json!({ "/v1/query": 30 })),
                    },
                    RawCacheConfigRow {
                        tenant_id: tenant_dirty,
                        enabled: true,
                        tenant_isolated: true,
                        api_ttl: Some(serde_json::json!(["not-a-map"])),
                    },
                ])
            },
        });

        let store =
            TenantCacheConfigStore::with_fetcher_and_timeout(Some(fetcher), REFRESH_HARD_TIMEOUT);
        let loaded = store.refresh_all().await.expect("refresh succeeds");
        assert_eq!(loaded, 2);

        let ok_snap = store.get(tenant_ok);
        assert!(ok_snap.enabled);
        assert!(ok_snap.tenant_isolated);
        assert_eq!(ok_snap.api_ttl.get("/v1/query"), Some(&60));

        let null_snap = store.get(tenant_null_ttl);
        assert!(null_snap.enabled);
        assert!(!null_snap.tenant_isolated);
        assert!(null_snap.api_ttl.is_empty());

        assert!(
            !store.get(tenant_disabled).enabled,
            "disabled rows must not be loaded into active snapshot"
        );
        assert!(
            !store.get(tenant_dirty).enabled,
            "dirty api_ttl row must be skipped without aborting valid rows"
        );
    }

    #[tokio::test]
    async fn refresh_error_and_timeout_retain_previous_snapshot() {
        let tenant = Uuid::from_u128(20);
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_clone = Arc::clone(&mode);

        let fetcher: Arc<dyn CacheConfigSnapshotFetcher> = Arc::new(FnSnapshotFetcher {
            f: move || {
                let current = mode_clone.load(Ordering::SeqCst);
                async move {
                    match current {
                        0 => Ok(vec![RawCacheConfigRow {
                            tenant_id: tenant,
                            enabled: true,
                            tenant_isolated: true,
                            api_ttl: Some(serde_json::json!({ "/v1/op": 45 })),
                        }]),
                        1 => Err(anyhow::anyhow!("connection refused")),
                        _ => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            Ok(Vec::new())
                        }
                    }
                }
            },
        });

        let store = TenantCacheConfigStore::with_fetcher_and_timeout(
            Some(fetcher),
            Duration::from_millis(60),
        );
        assert_eq!(store.refresh_all().await.expect("initial load"), 1);
        assert_eq!(store.get(tenant).api_ttl.get("/v1/op"), Some(&45));

        mode.store(1, Ordering::SeqCst);
        assert!(store.refresh_all().await.is_err());
        assert_eq!(
            store.get(tenant).api_ttl.get("/v1/op"),
            Some(&45),
            "DB error must keep previous valid snapshot"
        );

        mode.store(2, Ordering::SeqCst);
        assert!(store.refresh_all().await.is_err());
        assert_eq!(
            store.get(tenant).api_ttl.get("/v1/op"),
            Some(&45),
            "timeout must keep previous valid snapshot"
        );
    }

    #[tokio::test]
    async fn trigger_refresh_during_inflight_refresh_runs_followup_round() {
        let tenant = Uuid::from_u128(30);
        let round = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());

        let fetcher: Arc<dyn CacheConfigSnapshotFetcher> = Arc::new(FnSnapshotFetcher {
            f: {
                let round = Arc::clone(&round);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                move || {
                    let round = Arc::clone(&round);
                    let first_started = Arc::clone(&first_started);
                    let release_first = Arc::clone(&release_first);
                    async move {
                        let n = round.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            first_started.notify_one();
                            release_first.notified().await;
                            Ok(vec![RawCacheConfigRow {
                                tenant_id: tenant,
                                enabled: true,
                                tenant_isolated: true,
                                api_ttl: Some(serde_json::json!({ "/v1/op": 10 })),
                            }])
                        } else {
                            Ok(vec![RawCacheConfigRow {
                                tenant_id: tenant,
                                enabled: true,
                                tenant_isolated: true,
                                api_ttl: Some(serde_json::json!({ "/v1/op": 90 })),
                            }])
                        }
                    }
                }
            },
        });

        let store =
            TenantCacheConfigStore::with_fetcher_and_timeout(Some(fetcher), REFRESH_HARD_TIMEOUT);
        let done_first = store.trigger_refresh();
        first_started.notified().await;

        // While round 1 is blocked inside SQL, enqueue another refresh notification.
        let done_second = store.trigger_refresh();
        release_first.notify_one();

        tokio::time::timeout(Duration::from_secs(1), done_first.notified())
            .await
            .expect("first round completes");
        tokio::time::timeout(Duration::from_secs(1), done_second.notified())
            .await
            .expect("followup round completes");

        assert_eq!(round.load(Ordering::SeqCst), 2);
        assert_eq!(store.get(tenant).api_ttl.get("/v1/op"), Some(&90));
    }
}
