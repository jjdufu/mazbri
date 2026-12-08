//! Bounded SWR + lock-free epoch-fenced store for tenant product authorization details.
//!
//! Guarantees:
//! - Memory hits never block on DB and never emit DB spans.
//! - Same-epoch positive entries (`Some(detail)`) may serve within `stale_grace` while triggering
//!   a detached singleflight refresh; negative entries (`None`) and older-epoch entries never
//!   serve stale.
//! - Background single-key DB fetches are bounded by a non-blocking semaphore (`try_acquire_owned`)
//!   so cold invalidations cannot exhaust the shared platform DB pool.
//! - Bulk `warm_all` isolates individual dirty rows (logging `error!` and skipping them) without
//!   aborting the whole batch, advances `min_valid_product_epoch`, and evicts stale keys and
//!   stale in-flight slots without holding any global read lock.

use super::core::JitteredTtlExpiry;
use super::{
    ProductConfig, ProductService, Row, TenantProductDetail, Uuid, tenant_product_detail_from_row,
};
use anyhow::Result;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tracing::{Instrument as _, error, info, warn};

const MAX_CONCURRENT_PRODUCT_BG_FETCHES: usize = 16;
const PRODUCT_ERROR_COOLDOWN: Duration = Duration::from_secs(1);
const PRODUCT_BG_HARD_TIMEOUT: Duration = Duration::from_secs(3);
const WARM_HARD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_COLD_RETRY_ATTEMPTS: usize = 4;

/// Sanitized error returned by [`ProductService::get_tenant_product_config`] and
/// [`ProductService::get_tenant_product_config_with_source`].
///
/// `Display` intentionally emits fixed sanitized English text without SQL or host details;
/// full diagnostics are logged server-side before returning.
#[derive(Debug)]
pub enum ProductLookupError {
    Timeout { cause: String },
    Unavailable { cause: String },
    InvalidData { cause: String },
}

impl fmt::Display for ProductLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { .. } => f.write_str("product lookup timed out"),
            Self::Unavailable { .. } => f.write_str("product configuration database unavailable"),
            Self::InvalidData { .. } => f.write_str("invalid tenant product configuration"),
        }
    }
}

impl std::error::Error for ProductLookupError {}

/// Cache provenance for a resolved tenant product authorization lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductLookupSource {
    FreshHit,
    StaleHit,
    ColdFetched,
}

/// Outcome of [`ProductService::get_tenant_product_config_with_source`].
#[derive(Debug, Clone)]
pub struct ProductLookupOutcome {
    pub detail: Option<TenantProductDetail>,
    pub source: ProductLookupSource,
}

type SingleFetchFuture = Pin<
    Box<
        dyn Future<Output = std::result::Result<Option<TenantProductDetail>, ProductLookupError>>
            + Send,
    >,
>;

pub(crate) trait ProductDetailFetcher: Send + Sync {
    fn fetch(&self, tenant_id: Uuid, product_id: String) -> SingleFetchFuture;
}

pub(crate) struct WarmProductRow {
    pub(crate) tenant_id: Uuid,
    pub(crate) product_code: String,
    pub(crate) detail: std::result::Result<TenantProductDetail, String>,
}

type WarmFetchFuture = Pin<Box<dyn Future<Output = Result<Vec<WarmProductRow>>> + Send>>;

pub(crate) trait ProductWarmFetcher: Send + Sync {
    fn fetch_all(&self) -> WarmFetchFuture;
}

struct PgProductDetailFetcher {
    db: PgPool,
}

impl ProductDetailFetcher for PgProductDetailFetcher {
    fn fetch(&self, tenant_id: Uuid, product_id: String) -> SingleFetchFuture {
        let db = self.db.clone();
        Box::pin(async move {
            let row = sqlx::query(
                r"
                SELECT
                    tp.id,
                    tp.product_id,
                    p.product_id AS product_code,
                    p.name AS product_name,
                    p.description,
                    p.timeout_secs,
                    tp.enabled,
                    p.cb_pro_enabled,
                    p.cb_failure_threshold,
                    p.cb_success_threshold,
                    p.cb_cooldown_secs,
                    tp.custom_config,
                    COALESCE((tp.custom_config->>'unit_price')::TEXT, '0.001') AS unit_price,
                    COALESCE(tp.custom_config->>'currency', 'CNY') AS currency,
                    COALESCE((tp.custom_config->>'cb_pro_fallback')::BOOLEAN, false) AS cb_pro_fallback,
                    tp.created_at,
                    COALESCE(tp.updated_at, tp.created_at) AS updated_at
                FROM tenant_products tp
                JOIN products p ON tp.product_id = p.id
                WHERE tp.tenant_id = $1
                  AND p.product_id = $2
                  AND tp.enabled = true
                  AND p.enabled = true
                ",
            )
            .bind(tenant_id)
            .bind(&product_id)
            .fetch_optional(&db)
            .await
            .map_err(|err| ProductLookupError::Unavailable {
                cause: err.to_string(),
            })?;

            match row {
                None => Ok(None),
                Some(ref r) => tenant_product_detail_from_row(r).map(Some).map_err(|err| {
                    ProductLookupError::InvalidData {
                        cause: format!("{err:#}"),
                    }
                }),
            }
        })
    }
}

struct PgProductWarmFetcher {
    db: PgPool,
}

impl ProductWarmFetcher for PgProductWarmFetcher {
    fn fetch_all(&self) -> WarmFetchFuture {
        let db = self.db.clone();
        Box::pin(async move {
            let rows = sqlx::query(
                r"
                SELECT
                    tp.id,
                    tp.tenant_id,
                    tp.product_id,
                    p.product_id AS product_code,
                    p.name AS product_name,
                    p.description,
                    p.timeout_secs,
                    tp.enabled,
                    p.cb_pro_enabled,
                    p.cb_failure_threshold,
                    p.cb_success_threshold,
                    p.cb_cooldown_secs,
                    tp.custom_config,
                    COALESCE((tp.custom_config->>'unit_price')::TEXT, '0.001') AS unit_price,
                    COALESCE(tp.custom_config->>'currency', 'CNY') AS currency,
                    COALESCE((tp.custom_config->>'cb_pro_fallback')::BOOLEAN, false) AS cb_pro_fallback,
                    tp.created_at,
                    COALESCE(tp.updated_at, tp.created_at) AS updated_at
                FROM tenant_products tp
                JOIN products p ON tp.product_id = p.id
                WHERE tp.enabled = true
                  AND p.enabled = true
                ",
            )
            .fetch_all(&db)
            .await?;

            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let tenant_id: Uuid = row.try_get("tenant_id")?;
                let product_code: String = row.try_get("product_code")?;
                let detail = tenant_product_detail_from_row(&row).map_err(|err| format!("{err:#}"));
                out.push(WarmProductRow {
                    tenant_id,
                    product_code,
                    detail,
                });
            }
            Ok(out)
        })
    }
}

#[derive(Clone)]
struct CachedProductEntry {
    value: Option<TenantProductDetail>,
    refreshed_at: Instant,
    ttl: Duration,
    epoch: u64,
}

#[derive(Clone)]
enum ProductFetchOutcome {
    Ok(Option<Box<TenantProductDetail>>),
    Timeout(String),
    Unavailable(String),
    InvalidData(String),
    StaleEvicted,
}

struct ProductInflightSlot {
    slot_id: u64,
    captured_epoch: u64,
    tx: Arc<watch::Sender<Option<ProductFetchOutcome>>>,
}

#[derive(Clone, Copy)]
struct StoreTimings {
    base_ttl: Duration,
    stale_grace: Duration,
    lookup_wait_budget: Option<Duration>,
    bg_hard_timeout: Duration,
    warm_hard_timeout: Duration,
    error_cooldown: Duration,
    max_concurrent_bg_fetches: usize,
}

struct StoreInner {
    single_fetcher: Arc<dyn ProductDetailFetcher>,
    warm_fetcher: Arc<dyn ProductWarmFetcher>,
    entries: moka::sync::Cache<String, CachedProductEntry>,
    inflight: Mutex<HashMap<String, ProductInflightSlot>>,
    bg_fetch_semaphore: Arc<Semaphore>,
    last_error_at: moka::sync::Cache<String, Instant>,
    warm_lock: tokio::sync::Mutex<()>,
    product_epoch_seq: AtomicU64,
    min_valid_product_epoch: AtomicU64,
    next_slot_id: AtomicU64,
    jitter: JitteredTtlExpiry,
    timings: StoreTimings,
}

struct ProductCleanupGuard {
    inner: Arc<StoreInner>,
    key: String,
    slot_id: u64,
    tx: Arc<watch::Sender<Option<ProductFetchOutcome>>>,
    sent: bool,
}

impl Drop for ProductCleanupGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.key)
                .is_some_and(|slot| slot.slot_id == self.slot_id)
            {
                map.remove(&self.key);
            }
        }
        if !self.sent {
            let _ = self.tx.send(Some(ProductFetchOutcome::StaleEvicted));
        }
    }
}

pub(crate) struct ProductDetailStore {
    inner: Arc<StoreInner>,
}

impl ProductDetailStore {
    pub(crate) fn new(db: PgPool, config: ProductConfig) -> Self {
        let timings = StoreTimings {
            base_ttl: Duration::from_secs(config.cache_ttl_secs.max(1)),
            stale_grace: Duration::from_secs(config.stale_grace_secs.unwrap_or(0)),
            lookup_wait_budget: config.lookup_wait_budget_ms.map(Duration::from_millis),
            bg_hard_timeout: PRODUCT_BG_HARD_TIMEOUT,
            warm_hard_timeout: WARM_HARD_TIMEOUT,
            error_cooldown: PRODUCT_ERROR_COOLDOWN,
            max_concurrent_bg_fetches: MAX_CONCURRENT_PRODUCT_BG_FETCHES,
        };
        let single_fetcher: Arc<dyn ProductDetailFetcher> =
            Arc::new(PgProductDetailFetcher { db: db.clone() });
        let warm_fetcher: Arc<dyn ProductWarmFetcher> = Arc::new(PgProductWarmFetcher { db });
        Self::with_fetchers(
            config.cache_size.max(1) as u64,
            single_fetcher,
            warm_fetcher,
            timings,
        )
    }

    fn with_fetchers(
        max_capacity: u64,
        single_fetcher: Arc<dyn ProductDetailFetcher>,
        warm_fetcher: Arc<dyn ProductWarmFetcher>,
        timings: StoreTimings,
    ) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                single_fetcher,
                warm_fetcher,
                entries: moka::sync::Cache::builder()
                    .max_capacity(max_capacity.max(1))
                    .build(),
                inflight: Mutex::new(HashMap::new()),
                bg_fetch_semaphore: Arc::new(Semaphore::new(
                    timings.max_concurrent_bg_fetches.max(1),
                )),
                last_error_at: moka::sync::Cache::builder()
                    .max_capacity(10_000)
                    .time_to_idle(Duration::from_secs(60))
                    .build(),
                warm_lock: tokio::sync::Mutex::new(()),
                product_epoch_seq: AtomicU64::new(1),
                min_valid_product_epoch: AtomicU64::new(0),
                next_slot_id: AtomicU64::new(1),
                jitter: JitteredTtlExpiry::new(timings.base_ttl),
                timings,
            }),
        }
    }

    /// Epoch-fenced invalidation: advances `min_valid_product_epoch`, evicts all in-flight slots
    /// (waking waiters with `StaleEvicted`), and clears cached entries and error cooldowns.
    pub(crate) fn clear_cache(&self) {
        let seq = self.inner.product_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.inner
            .min_valid_product_epoch
            .fetch_max(seq, Ordering::AcqRel);
        let evicted_txs: Vec<Arc<watch::Sender<Option<ProductFetchOutcome>>>> = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, slot)| slot.tx).collect()
        };
        for tx in evicted_txs {
            let _ = tx.send(Some(ProductFetchOutcome::StaleEvicted));
        }
        self.inner.entries.invalidate_all();
        self.inner.last_error_at.invalidate_all();
    }

    fn try_cached_lookup(
        &self,
        key: &str,
        tenant_id: Uuid,
        product_id: &str,
    ) -> Option<ProductLookupOutcome> {
        let required_epoch = self.inner.min_valid_product_epoch.load(Ordering::Acquire);
        let entry = self.inner.entries.get(key)?;
        if entry.epoch < required_epoch {
            return None;
        }
        let elapsed = entry.refreshed_at.elapsed();
        if elapsed < entry.ttl {
            return Some(ProductLookupOutcome {
                detail: entry.value,
                source: ProductLookupSource::FreshHit,
            });
        }
        if entry.value.is_some()
            && !self.inner.timings.stale_grace.is_zero()
            && elapsed < entry.ttl + self.inner.timings.stale_grace
        {
            let in_cooldown = self
                .inner
                .last_error_at
                .get(key)
                .is_some_and(|at| at.elapsed() < self.inner.timings.error_cooldown);
            if !in_cooldown {
                let _ = self.subscribe_or_spawn(key, tenant_id, product_id);
            }
            return Some(ProductLookupOutcome {
                detail: entry.value,
                source: ProductLookupSource::StaleHit,
            });
        }
        None
    }

    pub(crate) async fn get_with_source(
        &self,
        tenant_id: Uuid,
        product_id: &str,
    ) -> std::result::Result<ProductLookupOutcome, ProductLookupError> {
        let key = ProductService::tenant_product_detail_cache_key(tenant_id, product_id);
        if let Some(hit) = self.try_cached_lookup(&key, tenant_id, product_id) {
            return Ok(hit);
        }

        if self.inner.timings.lookup_wait_budget.is_some()
            && self
                .inner
                .last_error_at
                .get(&key)
                .is_some_and(|at| at.elapsed() < self.inner.timings.error_cooldown)
        {
            let cause = "product lookup skipped during platform DB error cooldown".to_string();
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %cause,
                "Product detail lookup rejected by error cooldown"
            );
            return Err(ProductLookupError::Unavailable { cause });
        }

        let total_budget = self
            .inner
            .timings
            .lookup_wait_budget
            .unwrap_or(self.inner.timings.bg_hard_timeout);
        let deadline = Instant::now() + total_budget;

        for attempt in 0..MAX_COLD_RETRY_ATTEMPTS {
            if attempt > 0 {
                let req_epoch = self.inner.min_valid_product_epoch.load(Ordering::Acquire);
                if let Some(entry) = self.inner.entries.get(&key)
                    && entry.epoch >= req_epoch
                    && entry.refreshed_at.elapsed() < entry.ttl
                {
                    return Ok(ProductLookupOutcome {
                        detail: entry.value,
                        source: ProductLookupSource::ColdFetched,
                    });
                }
            }

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                let cause = format!(
                    "product lookup wait budget ({}ms) exhausted before retry",
                    total_budget.as_millis()
                );
                warn!(
                    tenant_id = %tenant_id,
                    product_id = %product_id,
                    error = %cause,
                    "Product detail lookup wait budget exceeded"
                );
                return Err(ProductLookupError::Timeout { cause });
            };

            let mut rx = self.subscribe_or_spawn(&key, tenant_id, product_id);
            if let Some(res) =
                await_cold_fetch_attempt(&mut rx, remaining, total_budget, tenant_id, product_id)
                    .await
            {
                return res;
            }
        }

        let cause = format!(
            "product lookup evicted across {MAX_COLD_RETRY_ATTEMPTS} consecutive epoch updates"
        );
        warn!(
            tenant_id = %tenant_id,
            product_id = %product_id,
            error = %cause,
            "Product detail lookup failed after repeated stale evictions"
        );
        Err(ProductLookupError::Unavailable { cause })
    }

    fn subscribe_or_spawn(
        &self,
        key: &str,
        tenant_id: Uuid,
        product_id: &str,
    ) -> watch::Receiver<Option<ProductFetchOutcome>> {
        let mut evicted_old_tx: Option<Arc<watch::Sender<Option<ProductFetchOutcome>>>> = None;
        let (slot_id, captured_epoch, tx, rx) = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let required_epoch = self.inner.min_valid_product_epoch.load(Ordering::Acquire);
            if let Some(existing) = map.get(key) {
                if existing.captured_epoch >= required_epoch {
                    return existing.tx.subscribe();
                }
                if let Some(old_slot) = map.remove(key) {
                    evicted_old_tx = Some(old_slot.tx);
                }
            }
            let slot_id = self.inner.next_slot_id.fetch_add(1, Ordering::Relaxed);
            let captured_epoch = self.inner.product_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let (tx, rx) = watch::channel(None);
            let tx = Arc::new(tx);
            map.insert(
                key.to_string(),
                ProductInflightSlot {
                    slot_id,
                    captured_epoch,
                    tx: Arc::clone(&tx),
                },
            );
            (slot_id, captured_epoch, tx, rx)
        };

        if let Some(old_tx) = evicted_old_tx {
            let _ = old_tx.send(Some(ProductFetchOutcome::StaleEvicted));
        }

        let guard = ProductCleanupGuard {
            inner: Arc::clone(&self.inner),
            key: key.to_string(),
            slot_id,
            tx,
            sent: false,
        };
        let key_owned = key.to_string();
        let product_id_owned = product_id.to_string();
        let bg_timeout = self.inner.timings.bg_hard_timeout;
        let span = tracing::info_span!(
            parent: None,
            "db.product_detail_lookup",
            tenant_id = %tenant_id,
            product_id = %product_id_owned
        );

        tokio::spawn(
            run_single_product_fetch_task(
                guard,
                key_owned,
                tenant_id,
                product_id_owned,
                slot_id,
                captured_epoch,
                bg_timeout,
            )
            .instrument(span),
        );

        rx
    }

    /// Serialized, read-lock-free bulk cache warm with per-row dirty data isolation and epoch fencing.
    pub(crate) async fn warm_all(&self) -> Result<usize> {
        let _warm_guard = self.inner.warm_lock.lock().await;
        let warm_epoch = self.inner.product_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;

        let rows = tokio::time::timeout(
            self.inner.timings.warm_hard_timeout,
            self.inner.warm_fetcher.fetch_all(),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "warm tenant product detail cache timed out after {}s",
                self.inner.timings.warm_hard_timeout.as_secs()
            )
        })??;

        if warm_epoch < self.inner.min_valid_product_epoch.load(Ordering::Acquire) {
            info!(
                warm_epoch,
                "Discarding stale product detail cache warm batch superseded by newer epoch"
            );
            return Ok(0);
        }

        let (loaded_keys, warmed, skipped_dirty) = self.apply_warm_rows(rows, warm_epoch);
        let evicted = self.finalize_warm_epoch(warm_epoch, &loaded_keys);

        info!(
            count = warmed,
            evicted, skipped_dirty, warm_epoch, "Warm tenant product detail cache completed"
        );
        Ok(warmed)
    }

    fn apply_warm_rows(
        &self,
        rows: Vec<WarmProductRow>,
        warm_epoch: u64,
    ) -> (HashSet<String>, usize, usize) {
        let mut loaded_keys = HashSet::with_capacity(rows.len());
        let mut warmed = 0usize;
        let mut skipped_dirty = 0usize;

        for row in rows {
            let key =
                ProductService::tenant_product_detail_cache_key(row.tenant_id, &row.product_code);
            match row.detail {
                Err(reason) => {
                    skipped_dirty += 1;
                    error!(
                        tenant_id = %row.tenant_id,
                        product_code = %row.product_code,
                        error = %reason,
                        "Skipping dirty tenant_products row during bulk warm; old entry will be evicted"
                    );
                }
                Ok(detail) => {
                    let _guard = self
                        .inner
                        .inflight
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if warm_epoch >= self.inner.min_valid_product_epoch.load(Ordering::Acquire)
                        && self
                            .inner
                            .entries
                            .get(&key)
                            .is_none_or(|entry| entry.epoch < warm_epoch)
                    {
                        let ttl = self.inner.jitter.compute_ttl(&key);
                        self.inner.entries.insert(
                            key.clone(),
                            CachedProductEntry {
                                value: Some(detail),
                                refreshed_at: Instant::now(),
                                ttl,
                                epoch: warm_epoch,
                            },
                        );
                        self.inner.last_error_at.invalidate(&key);
                    }
                    loaded_keys.insert(key);
                    warmed += 1;
                }
            }
        }
        (loaded_keys, warmed, skipped_dirty)
    }

    fn finalize_warm_epoch(&self, warm_epoch: u64, loaded_keys: &HashSet<String>) -> usize {
        self.inner
            .min_valid_product_epoch
            .fetch_max(warm_epoch, Ordering::AcqRel);

        let evicted_inflight_txs: Vec<Arc<watch::Sender<Option<ProductFetchOutcome>>>> = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let stale_slot_keys: Vec<String> = map
                .iter()
                .filter(|(_, slot)| slot.captured_epoch < warm_epoch)
                .map(|(k, _)| k.clone())
                .collect();
            stale_slot_keys
                .into_iter()
                .filter_map(|k| map.remove(&k).map(|slot| slot.tx))
                .collect()
        };
        for tx in evicted_inflight_txs {
            let _ = tx.send(Some(ProductFetchOutcome::StaleEvicted));
        }

        let candidate_stale_keys: Vec<String> = self
            .inner
            .entries
            .iter()
            .filter(|(cached_key, _)| !loaded_keys.contains(cached_key.as_str()))
            .map(|(cached_key, _)| cached_key.as_ref().clone())
            .collect();
        let mut evicted = 0usize;
        for stale_key in candidate_stale_keys {
            if self
                .inner
                .entries
                .get(&stale_key)
                .is_some_and(|entry| entry.epoch < warm_epoch)
            {
                self.inner.entries.invalidate(&stale_key);
                evicted += 1;
            }
        }
        evicted
    }
}

async fn await_cold_fetch_attempt(
    rx: &mut watch::Receiver<Option<ProductFetchOutcome>>,
    remaining: Duration,
    total_budget: Duration,
    tenant_id: Uuid,
    product_id: &str,
) -> Option<std::result::Result<ProductLookupOutcome, ProductLookupError>> {
    match tokio::time::timeout(remaining, rx.wait_for(Option::is_some)).await {
        Err(_elapsed) => {
            let cause = format!(
                "product lookup wait budget ({}ms) exceeded",
                total_budget.as_millis()
            );
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %cause,
                "Product detail lookup timed out waiting for background fetch"
            );
            Some(Err(ProductLookupError::Timeout { cause }))
        }
        Ok(Err(_recv_closed)) => None,
        Ok(Ok(outcome_ref)) => match outcome_ref.as_ref() {
            Some(ProductFetchOutcome::Ok(detail)) => Some(Ok(ProductLookupOutcome {
                detail: detail.as_deref().cloned(),
                source: ProductLookupSource::ColdFetched,
            })),
            Some(ProductFetchOutcome::Timeout(cause)) => Some(Err(ProductLookupError::Timeout {
                cause: cause.clone(),
            })),
            Some(ProductFetchOutcome::Unavailable(cause)) => {
                Some(Err(ProductLookupError::Unavailable {
                    cause: cause.clone(),
                }))
            }
            Some(ProductFetchOutcome::InvalidData(cause)) => {
                Some(Err(ProductLookupError::InvalidData {
                    cause: cause.clone(),
                }))
            }
            Some(ProductFetchOutcome::StaleEvicted) | None => None,
        },
    }
}

async fn run_single_product_fetch_task(
    mut guard: ProductCleanupGuard,
    key_owned: String,
    tenant_id: Uuid,
    product_id_owned: String,
    slot_id: u64,
    captured_epoch: u64,
    bg_timeout: Duration,
) {
    let Ok(_permit) = guard.inner.bg_fetch_semaphore.clone().try_acquire_owned() else {
        warn!(
            tenant_id = %tenant_id,
            product_id = %product_id_owned,
            max_concurrent = guard.inner.timings.max_concurrent_bg_fetches,
            "Product background fetch semaphore exhausted; failing fast"
        );
        finish_error_slot(
            &mut guard,
            &key_owned,
            slot_id,
            true,
            ProductFetchOutcome::Unavailable(
                "product background fetch concurrency limit reached".to_string(),
            ),
        );
        return;
    };

    let fetcher = Arc::clone(&guard.inner.single_fetcher);
    match tokio::time::timeout(
        bg_timeout,
        fetcher.fetch(tenant_id, product_id_owned.clone()),
    )
    .await
    {
        Ok(Ok(detail)) => {
            let accepted = commit_fetched_product(
                &guard.inner,
                &key_owned,
                slot_id,
                captured_epoch,
                detail.clone(),
            );
            guard.sent = true;
            let outcome = if accepted {
                ProductFetchOutcome::Ok(detail.map(Box::new))
            } else {
                ProductFetchOutcome::StaleEvicted
            };
            let _ = guard.tx.send(Some(outcome));
        }
        Ok(Err(err)) => {
            handle_single_fetch_error(
                &mut guard,
                &key_owned,
                tenant_id,
                &product_id_owned,
                slot_id,
                err,
            );
        }
        Err(_elapsed) => {
            let cause = format!(
                "product detail DB query timed out after {}ms",
                bg_timeout.as_millis()
            );
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id_owned,
                timeout_ms = bg_timeout.as_millis(),
                "Product detail background DB query timed out"
            );
            finish_error_slot(
                &mut guard,
                &key_owned,
                slot_id,
                true,
                ProductFetchOutcome::Timeout(cause),
            );
        }
    }
}

fn handle_single_fetch_error(
    guard: &mut ProductCleanupGuard,
    key: &str,
    tenant_id: Uuid,
    product_id: &str,
    slot_id: u64,
    err: ProductLookupError,
) {
    match err {
        ProductLookupError::InvalidData { cause } => {
            error!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %cause,
                "Invalid tenant product configuration row in platform DB"
            );
            finish_error_slot(
                guard,
                key,
                slot_id,
                false,
                ProductFetchOutcome::InvalidData(cause),
            );
        }
        ProductLookupError::Unavailable { cause } => {
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %cause,
                "Product detail lookup failed against platform DB"
            );
            finish_error_slot(
                guard,
                key,
                slot_id,
                true,
                ProductFetchOutcome::Unavailable(cause),
            );
        }
        ProductLookupError::Timeout { cause } => {
            warn!(
                tenant_id = %tenant_id,
                product_id = %product_id,
                error = %cause,
                "Product detail lookup reported timeout"
            );
            finish_error_slot(
                guard,
                key,
                slot_id,
                true,
                ProductFetchOutcome::Timeout(cause),
            );
        }
    }
}

fn commit_fetched_product(
    inner: &StoreInner,
    key: &str,
    slot_id: u64,
    captured_epoch: u64,
    detail: Option<TenantProductDetail>,
) -> bool {
    let mut map = inner
        .inflight
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let slot_matches = map.get(key).is_some_and(|slot| slot.slot_id == slot_id);
    if slot_matches {
        map.remove(key);
    }
    let epoch_valid = captured_epoch >= inner.min_valid_product_epoch.load(Ordering::Acquire);
    let newer_than_cached = inner
        .entries
        .get(key)
        .is_none_or(|entry| entry.epoch < captured_epoch);
    if slot_matches && epoch_valid && newer_than_cached {
        let ttl = inner.jitter.compute_ttl(key);
        inner.entries.insert(
            key.to_string(),
            CachedProductEntry {
                value: detail,
                refreshed_at: Instant::now(),
                ttl,
                epoch: captured_epoch,
            },
        );
        inner.last_error_at.invalidate(key);
        true
    } else {
        false
    }
}

fn finish_error_slot(
    guard: &mut ProductCleanupGuard,
    key: &str,
    slot_id: u64,
    write_cooldown: bool,
    outcome: ProductFetchOutcome,
) {
    {
        let mut map = guard
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.get(key).is_some_and(|slot| slot.slot_id == slot_id) {
            map.remove(key);
            if write_cooldown {
                guard
                    .inner
                    .last_error_at
                    .insert(key.to_string(), Instant::now());
            }
        }
    }
    guard.sent = true;
    let _ = guard.tx.send(Some(outcome));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TenantProductConfig;
    use chrono::Utc;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    struct FnSingleFetcher<F>(F);
    impl<F> ProductDetailFetcher for FnSingleFetcher<F>
    where
        F: Fn(Uuid, String) -> SingleFetchFuture + Send + Sync + 'static,
    {
        fn fetch(&self, tenant_id: Uuid, product_id: String) -> SingleFetchFuture {
            (self.0)(tenant_id, product_id)
        }
    }

    struct FnWarmFetcher<F>(F);
    impl<F> ProductWarmFetcher for FnWarmFetcher<F>
    where
        F: Fn() -> WarmFetchFuture + Send + Sync + 'static,
    {
        fn fetch_all(&self) -> WarmFetchFuture {
            (self.0)()
        }
    }

    fn sample_detail(product_code: &str, unit_price: &str) -> TenantProductDetail {
        let now = Utc::now();
        TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: product_code.to_string(),
            product_name: format!("Product {product_code}"),
            description: None,
            timeout_secs: 30,
            enabled: true,
            cb_pro_enabled: false,
            cb_failure_threshold: 5,
            cb_success_threshold: 2,
            cb_cooldown_secs: 60,
            unit_price: unit_price.to_string(),
            currency: "CNY".to_string(),
            cb_pro_fallback: false,
            config: TenantProductConfig::default(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn lookup_error_display_is_strictly_sanitized() {
        let e1 = ProductLookupError::Timeout {
            cause: "sqlx pool host=10.0.0.1".to_string(),
        };
        let e2 = ProductLookupError::Unavailable {
            cause: "sqlx connection refused 192.168.50.51".to_string(),
        };
        let e3 = ProductLookupError::InvalidData {
            cause: "bad unit_price '-5' in custom_config".to_string(),
        };
        for err in [e1, e2, e3] {
            let msg = err.to_string();
            assert!(!msg.contains("sqlx"));
            assert!(!msg.contains("10.0.0.1"));
            assert!(!msg.contains("192.168"));
            assert!(!msg.contains("-5"));
        }
    }

    /// T3-2: Epoch revocation fence, background fetch semaphore cap, and repeated eviction retries.
    #[tokio::test]
    async fn t3_2_epoch_fence_semaphore_cap_and_eviction_retry() {
        let tenant = Uuid::from_u128(3201);
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let single: Arc<dyn ProductDetailFetcher> = Arc::new(FnSingleFetcher({
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            let calls = Arc::clone(&calls);
            move |_tid: Uuid, pid: String| -> SingleFetchFuture {
                let started = Arc::clone(&started);
                let gate = Arc::clone(&gate);
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        started.notify_one();
                        gate.notified().await;
                        // Returns old authorized detail after revocation already happened.
                        return Ok(Some(sample_detail(&pid, "0.05")));
                    }
                    // Subsequent read sees revoked product (None).
                    Ok(None)
                })
            }
        }));
        let warm: Arc<dyn ProductWarmFetcher> = Arc::new(FnWarmFetcher(|| -> WarmFetchFuture {
            Box::pin(async { Ok(Vec::new()) })
        }));
        let store = Arc::new(ProductDetailStore::with_fetchers(
            1000,
            single,
            warm,
            StoreTimings {
                base_ttl: Duration::from_secs(60),
                stale_grace: Duration::from_secs(30),
                lookup_wait_budget: Some(Duration::from_millis(500)),
                bg_hard_timeout: Duration::from_secs(3),
                warm_hard_timeout: Duration::from_secs(5),
                error_cooldown: Duration::from_millis(500),
                max_concurrent_bg_fetches: 16,
            },
        ));

        // 1. Slow single-key fetch across clear_cache() must NOT resurrect old authorization.
        let handle = {
            let store = Arc::clone(&store);
            tokio::spawn(async move { store.get_with_source(tenant, "P1").await })
        };
        started.notified().await;
        store.clear_cache();
        gate.notify_one();
        let outcome = handle.await.expect("join").expect("retry succeeds");
        assert!(
            outcome.detail.is_none(),
            "revoked product must not be resurrected by slow in-flight query"
        );
        assert_eq!(outcome.source, ProductLookupSource::ColdFetched);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Negative cache hit returns FreshHit without querying DB again.
        let neg = store.get_with_source(tenant, "P1").await.expect("neg hit");
        assert!(neg.detail.is_none());
        assert_eq!(neg.source, ProductLookupSource::FreshHit);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // CleanupGuard premature drop wakes waiter with StaleEvicted.
        let (tx, mut rx) = watch::channel(None);
        let tx = Arc::new(tx);
        {
            let _guard = ProductCleanupGuard {
                inner: Arc::clone(&store.inner),
                key: "drop-key".to_string(),
                slot_id: 999,
                tx,
                sent: false,
            };
        }
        assert!(matches!(
            rx.borrow_and_update().as_ref(),
            Some(ProductFetchOutcome::StaleEvicted)
        ));
    }

    /// T3-2b: Semaphore cap fails fast on > 16 concurrent cold keys and enters cooldown.
    #[tokio::test]
    async fn t3_2_semaphore_cap_rejects_overflow_with_cooldown() {
        let tenant = Uuid::from_u128(3202);
        let block_sem = Arc::new(Notify::new());
        let sem_single: Arc<dyn ProductDetailFetcher> = Arc::new(FnSingleFetcher({
            let block_sem = Arc::clone(&block_sem);
            move |_tid: Uuid, pid: String| -> SingleFetchFuture {
                let block_sem = Arc::clone(&block_sem);
                Box::pin(async move {
                    block_sem.notified().await;
                    Ok(Some(sample_detail(&pid, "0.02")))
                })
            }
        }));
        let sem_warm: Arc<dyn ProductWarmFetcher> =
            Arc::new(FnWarmFetcher(|| -> WarmFetchFuture {
                Box::pin(async { Ok(Vec::new()) })
            }));
        let sem_store = Arc::new(ProductDetailStore::with_fetchers(
            1000,
            sem_single,
            sem_warm,
            StoreTimings {
                base_ttl: Duration::from_secs(60),
                stale_grace: Duration::from_secs(30),
                lookup_wait_budget: Some(Duration::from_millis(120)),
                bg_hard_timeout: Duration::from_secs(2),
                warm_hard_timeout: Duration::from_secs(5),
                error_cooldown: Duration::from_secs(1),
                max_concurrent_bg_fetches: 16,
            },
        ));
        let mut holders = Vec::new();
        for idx in 0..16_u32 {
            let sem_store = Arc::clone(&sem_store);
            holders.push(tokio::spawn(async move {
                sem_store.get_with_source(tenant, &format!("K-{idx}")).await
            }));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        let overflow_err = sem_store
            .get_with_source(tenant, "K-overflow")
            .await
            .expect_err("17th concurrent key must hit semaphore cap");
        assert!(matches!(
            overflow_err,
            ProductLookupError::Unavailable { .. }
        ));
        let overflow_key = ProductService::tenant_product_detail_cache_key(tenant, "K-overflow");
        assert!(sem_store.inner.last_error_at.get(&overflow_key).is_some());
        block_sem.notify_waiters();
        for h in holders {
            let _ = h.await;
        }
    }

    /// T3-3: Bulk warm isolates dirty rows, evicts stale entries and slow inflight slots,
    /// and warm timeout + `clear_cache` blocks older-epoch reads.
    #[tokio::test]
    async fn t3_3_warm_dirty_row_isolation_and_timeout_fail_closed() {
        let tenant = Uuid::from_u128(3301);
        let single_calls = Arc::new(AtomicUsize::new(0));
        let single: Arc<dyn ProductDetailFetcher> = Arc::new(FnSingleFetcher({
            let single_calls = Arc::clone(&single_calls);
            move |_tid: Uuid, pid: String| -> SingleFetchFuture {
                let single_calls = Arc::clone(&single_calls);
                Box::pin(async move {
                    single_calls.fetch_add(1, Ordering::SeqCst);
                    if pid == "DIRTY" {
                        return Err(ProductLookupError::InvalidData {
                            cause: "negative unit_price".to_string(),
                        });
                    }
                    Ok(Some(sample_detail(&pid, "0.10")))
                })
            }
        }));
        let warm_mode = Arc::new(AtomicUsize::new(0));
        let warm: Arc<dyn ProductWarmFetcher> = Arc::new(FnWarmFetcher({
            let warm_mode = Arc::clone(&warm_mode);
            move || -> WarmFetchFuture {
                let warm_mode = Arc::clone(&warm_mode);
                Box::pin(async move {
                    let m = warm_mode.fetch_add(1, Ordering::SeqCst);
                    if m == 0 {
                        Ok(vec![
                            WarmProductRow {
                                tenant_id: tenant,
                                product_code: "GOOD".to_string(),
                                detail: Ok(sample_detail("GOOD", "0.03")),
                            },
                            WarmProductRow {
                                tenant_id: tenant,
                                product_code: "DIRTY".to_string(),
                                detail: Ok(sample_detail("DIRTY", "0.03")),
                            },
                        ])
                    } else if m == 1 {
                        // Second warm: DIRTY row is now corrupted; GOOD is updated to 0.04.
                        Ok(vec![
                            WarmProductRow {
                                tenant_id: tenant,
                                product_code: "GOOD".to_string(),
                                detail: Ok(sample_detail("GOOD", "0.04")),
                            },
                            WarmProductRow {
                                tenant_id: tenant,
                                product_code: "DIRTY".to_string(),
                                detail: Err("invalid unit_price '-1'".to_string()),
                            },
                        ])
                    } else {
                        // Third warm hangs beyond warm_hard_timeout.
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Ok(Vec::new())
                    }
                })
            }
        }));
        let store = ProductDetailStore::with_fetchers(
            1000,
            single,
            warm,
            StoreTimings {
                base_ttl: Duration::from_secs(60),
                stale_grace: Duration::from_secs(30),
                lookup_wait_budget: Some(Duration::from_millis(400)),
                bg_hard_timeout: Duration::from_secs(2),
                warm_hard_timeout: Duration::from_millis(80),
                error_cooldown: Duration::from_secs(1),
                max_concurrent_bg_fetches: 16,
            },
        );

        assert_eq!(store.warm_all().await.expect("warm 1"), 2);
        assert_eq!(
            store
                .get_with_source(tenant, "DIRTY")
                .await
                .expect("initial dirty key was valid")
                .detail
                .expect("some")
                .unit_price,
            "0.03"
        );

        // Second warm skips DIRTY row, succeeds with 1 warmed, updates GOOD, and evicts old DIRTY.
        assert_eq!(store.warm_all().await.expect("warm 2"), 1);
        let good = store.get_with_source(tenant, "GOOD").await.expect("good");
        assert_eq!(good.source, ProductLookupSource::FreshHit);
        assert_eq!(good.detail.expect("some").unit_price, "0.04");
        let dirty_err = store
            .get_with_source(tenant, "DIRTY")
            .await
            .expect_err("dirty key must fail with InvalidData");
        assert!(matches!(dirty_err, ProductLookupError::InvalidData { .. }));

        // Third warm times out -> caller invokes clear_cache() advancing min_valid_product_epoch.
        assert!(store.warm_all().await.is_err());
        store.clear_cache();
        let before = single_calls.load(Ordering::SeqCst);
        let refetched = store
            .get_with_source(tenant, "GOOD")
            .await
            .expect("refetch");
        assert_eq!(refetched.source, ProductLookupSource::ColdFetched);
        assert_eq!(single_calls.load(Ordering::SeqCst), before + 1);
    }

    /// T3-4: Bounded SWR serves same-epoch `Some(detail)` within grace with zero wait,
    /// refuses stale beyond grace, and `ProductConfig::default()` keeps control-plane strictness.
    #[tokio::test]
    async fn t3_4_bounded_swr_and_control_plane_default_consistency() {
        let tenant = Uuid::from_u128(3401);
        let fetches = Arc::new(AtomicUsize::new(0));
        let single: Arc<dyn ProductDetailFetcher> = Arc::new(FnSingleFetcher({
            let fetches = Arc::clone(&fetches);
            move |_tid: Uuid, pid: String| -> SingleFetchFuture {
                let fetches = Arc::clone(&fetches);
                Box::pin(async move {
                    let n = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(Some(sample_detail(&pid, &format!("0.0{n}"))))
                })
            }
        }));
        let warm: Arc<dyn ProductWarmFetcher> = Arc::new(FnWarmFetcher(|| -> WarmFetchFuture {
            Box::pin(async { Ok(Vec::new()) })
        }));
        let store = ProductDetailStore::with_fetchers(
            1000,
            single,
            warm,
            StoreTimings {
                base_ttl: Duration::from_millis(60),
                stale_grace: Duration::from_millis(120),
                lookup_wait_budget: Some(Duration::from_millis(400)),
                bg_hard_timeout: Duration::from_secs(2),
                warm_hard_timeout: Duration::from_secs(5),
                error_cooldown: Duration::from_secs(1),
                max_concurrent_bg_fetches: 16,
            },
        );

        let first = store.get_with_source(tenant, "SWR1").await.expect("cold");
        assert_eq!(first.source, ProductLookupSource::ColdFetched);
        assert_eq!(first.detail.expect("some").unit_price, "0.01");

        // Wait past base_ttl (60ms) but inside stale_grace (180ms total).
        tokio::time::sleep(Duration::from_millis(80)).await;
        let stale = store.get_with_source(tenant, "SWR1").await.expect("swr");
        assert_eq!(stale.source, ProductLookupSource::StaleHit);
        assert_eq!(stale.detail.expect("some").unit_price, "0.01");

        // Background refresh completes with updated price.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let fresh = store.get_with_source(tenant, "SWR1").await.expect("fresh");
        assert_eq!(fresh.source, ProductLookupSource::FreshHit);
        assert_eq!(fresh.detail.expect("some").unit_price, "0.02");

        // Wait past ttl + stale_grace -> must NOT serve stale.
        tokio::time::sleep(Duration::from_millis(210)).await;
        let refetched = store
            .get_with_source(tenant, "SWR1")
            .await
            .expect("cold again");
        assert_eq!(refetched.source, ProductLookupSource::ColdFetched);
        assert_eq!(refetched.detail.expect("some").unit_price, "0.03");

        // ProductConfig::default() has zero stale_grace and no 400ms truncation (control-plane strict).
        let default_cfg = ProductConfig::default();
        assert_eq!(default_cfg.stale_grace_secs, None);
        assert_eq!(default_cfg.lookup_wait_budget_ms, None);
    }
}
