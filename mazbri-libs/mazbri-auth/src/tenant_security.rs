use mazbri_core::num::SaturatingFrom;
use sqlx::{PgPool, Row, postgres::PgRow};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tracing::{Instrument as _, warn};
use uuid::Uuid;

const TENANT_SECURITY_CACHE_TTL_SECS: u64 = 300;
const TENANT_SECURITY_CACHE_MAX_CAPACITY: u64 = 50_000;
const SECURITY_COLD_WAIT_BUDGET: Duration = Duration::from_millis(400);
const SECURITY_BG_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const SECURITY_WARM_HARD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_SECURITY_BG_FETCHES: usize = 64;
const MAX_SECURITY_EVICTION_RETRIES: usize = 4;

const SELECT_SINGLE_TENANT_SECURITY_SQL: &str = r"
SELECT t.id, t.tenant_code, t.name, t.enabled, t.token_expiration_secs,
       COALESCE(
           ARRAY(
               SELECT host(w.ip_address) || '/' || w.cidr::text
               FROM ip_whitelist w
               WHERE w.tenant_id = t.id AND w.is_active = true
           ),
           ARRAY[]::text[]
       ) AS whitelist
FROM tenants t
WHERE t.id = $1
";

const SELECT_ALL_TENANT_SECURITY_SQL: &str = r"
SELECT t.id, t.tenant_code, t.name, t.enabled, t.token_expiration_secs,
       COALESCE(
           ARRAY(
               SELECT host(w.ip_address) || '/' || w.cidr::text
               FROM ip_whitelist w
               WHERE w.tenant_id = t.id AND w.is_active = true
           ),
           ARRAY[]::text[]
       ) AS whitelist
FROM tenants t
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompiledCidr {
    V4 { net: u32, mask: u32 },
    V6 { net: u128, mask: u128 },
    NeverMatch,
}

#[derive(Debug, Clone)]
enum CompiledWhitelist {
    NotConfigured,
    Rules(Vec<CompiledCidr>),
    Invalid(String),
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

impl CompiledWhitelist {
    fn compile(entries: &[String]) -> Self {
        if entries.is_empty() {
            return Self::NotConfigured;
        }
        let mut rules = Vec::with_capacity(entries.len());
        for cidr in entries {
            let Some((ip_part, prefix_part)) = cidr.split_once('/') else {
                return Self::Invalid(format!("Invalid CIDR format: {cidr}"));
            };
            if prefix_part.contains('/') {
                return Self::Invalid(format!("Invalid CIDR format: {cidr}"));
            }
            let Ok(parsed_ip) = ip_part.parse::<IpAddr>() else {
                return Self::Invalid(format!("Invalid IP address '{ip_part}'"));
            };
            let Ok(prefix_len) = prefix_part.parse::<u8>() else {
                return Self::Invalid(format!("Invalid prefix length '{prefix_part}'"));
            };
            match normalize_ip(parsed_ip) {
                IpAddr::V4(v4) => {
                    if prefix_len > 32 {
                        rules.push(CompiledCidr::NeverMatch);
                    } else {
                        let mask = if prefix_len == 0 {
                            0
                        } else {
                            u32::MAX << (32 - prefix_len)
                        };
                        rules.push(CompiledCidr::V4 {
                            net: u32::from(v4) & mask,
                            mask,
                        });
                    }
                }
                IpAddr::V6(v6) => {
                    if prefix_len > 128 {
                        rules.push(CompiledCidr::NeverMatch);
                    } else {
                        let mask = if prefix_len == 0 {
                            0
                        } else {
                            u128::MAX << (128 - prefix_len)
                        };
                        rules.push(CompiledCidr::V6 {
                            net: u128::from(v6) & mask,
                            mask,
                        });
                    }
                }
            }
        }
        Self::Rules(rules)
    }

    fn evaluate(&self, client_ip: Option<IpAddr>) -> Result<(), TenantAccessError> {
        match self {
            Self::NotConfigured => Ok(()),
            Self::Invalid(msg) => Err(TenantAccessError::Internal(msg.clone())),
            Self::Rules(rules) => {
                let Some(raw_ip) = client_ip else {
                    return Err(TenantAccessError::IpForbidden(
                        "missing_client_ip".to_string(),
                    ));
                };
                let normalized = normalize_ip(raw_ip);
                let matched = match normalized {
                    IpAddr::V4(v4) => {
                        let bits = u32::from(v4);
                        rules.iter().any(|rule| {
                            matches!(rule, CompiledCidr::V4 { net, mask } if (bits & *mask) == *net)
                        })
                    }
                    IpAddr::V6(v6) => {
                        let bits = u128::from(v6);
                        rules.iter().any(|rule| {
                            matches!(rule, CompiledCidr::V6 { net, mask } if (bits & *mask) == *net)
                        })
                    }
                };
                if matched {
                    Ok(())
                } else {
                    Err(TenantAccessError::IpForbidden(normalized.to_string()))
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct TenantSecuritySnapshot {
    pub code: String,
    pub name: String,
    pub enabled: bool,
    pub token_expiration_secs: Option<usize>,
    compiled_whitelist: Arc<CompiledWhitelist>,
}

impl TenantSecuritySnapshot {
    #[must_use]
    pub fn new(
        code: String,
        name: String,
        enabled: bool,
        token_expiration_secs: Option<usize>,
        whitelist: &[String],
    ) -> Self {
        Self {
            code,
            name,
            enabled,
            token_expiration_secs,
            compiled_whitelist: Arc::new(CompiledWhitelist::compile(whitelist)),
        }
    }

    /// Evaluates pre-compiled IP whitelist rules against `client_ip` (Fail-Closed on missing IP).
    ///
    /// # Errors
    ///
    /// Returns [`TenantAccessError::IpForbidden`] when client IP is missing or not allowed,
    /// or [`TenantAccessError::Internal`] when a stored CIDR rule is malformed.
    pub fn evaluate_ip(&self, client_ip: Option<IpAddr>) -> Result<(), TenantAccessError> {
        self.compiled_whitelist.evaluate(client_ip)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantAccessError {
    NotFound,
    Suspended,
    IpForbidden(String),
    Internal(String),
}

type SecuritySingleFetchFuture =
    Pin<Box<dyn Future<Output = Result<Option<Arc<TenantSecuritySnapshot>>, String>> + Send>>;
type SecurityWarmFetchFuture =
    Pin<Box<dyn Future<Output = Result<Vec<(Uuid, Arc<TenantSecuritySnapshot>)>, String>> + Send>>;

trait TenantSecurityFetcher: Send + Sync {
    fn fetch_single(&self, tenant_id: Uuid) -> SecuritySingleFetchFuture;
    fn fetch_all(&self) -> SecurityWarmFetchFuture;
}

struct PgTenantSecurityFetcher {
    db: Arc<PgPool>,
}

impl TenantSecurityFetcher for PgTenantSecurityFetcher {
    fn fetch_single(&self, tenant_id: Uuid) -> SecuritySingleFetchFuture {
        let db = Arc::clone(&self.db);
        Box::pin(async move {
            let maybe_row = sqlx::query(SELECT_SINGLE_TENANT_SECURITY_SQL)
                .bind(tenant_id)
                .fetch_optional(&*db)
                .await
                .map_err(|err| format!("query tenant security failed: {err}"))?;
            let Some(row) = maybe_row else {
                return Ok(None);
            };
            let (_, snapshot) = decode_tenant_security_row(&row)?;
            Ok(Some(snapshot))
        })
    }

    fn fetch_all(&self) -> SecurityWarmFetchFuture {
        let db = Arc::clone(&self.db);
        Box::pin(async move {
            let rows = sqlx::query(SELECT_ALL_TENANT_SECURITY_SQL)
                .fetch_all(&*db)
                .await
                .map_err(|err| format!("warm_all_tenants query failed: {err}"))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.push(decode_tenant_security_row(row)?);
            }
            Ok(out)
        })
    }
}

#[derive(Clone)]
struct CachedSecurityEntry {
    value: Option<Arc<TenantSecuritySnapshot>>,
    fresh_until: Instant,
    epoch: u64,
}

#[derive(Clone)]
enum SecurityFetchOutcome {
    Ok(Option<Arc<TenantSecuritySnapshot>>),
    Unavailable,
    StaleEvicted,
}

struct SecurityInflightSlot {
    slot_id: u64,
    captured_epoch: u64,
    tx: Arc<watch::Sender<Option<SecurityFetchOutcome>>>,
}

#[derive(Clone, Copy)]
struct SecurityCacheTimings {
    ttl: Duration,
    cold_wait_budget: Duration,
    bg_hard_timeout: Duration,
    warm_hard_timeout: Duration,
    max_concurrent_bg_fetches: usize,
}

impl Default for SecurityCacheTimings {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(TENANT_SECURITY_CACHE_TTL_SECS),
            cold_wait_budget: SECURITY_COLD_WAIT_BUDGET,
            bg_hard_timeout: SECURITY_BG_HARD_TIMEOUT,
            warm_hard_timeout: SECURITY_WARM_HARD_TIMEOUT,
            max_concurrent_bg_fetches: MAX_CONCURRENT_SECURITY_BG_FETCHES,
        }
    }
}

struct SecurityCacheInner {
    fetcher: Arc<dyn TenantSecurityFetcher>,
    entries: moka::sync::Cache<Uuid, CachedSecurityEntry>,
    inflight: Mutex<HashMap<Uuid, SecurityInflightSlot>>,
    bg_fetch_semaphore: Arc<Semaphore>,
    warm_lock: tokio::sync::Mutex<()>,
    security_epoch_seq: AtomicU64,
    min_valid_security_epoch: AtomicU64,
    next_slot_id: AtomicU64,
    jitter_hasher: std::collections::hash_map::RandomState,
    timings: SecurityCacheTimings,
}

impl SecurityCacheInner {
    fn jittered_ttl(&self, tenant_id: Uuid) -> Duration {
        use std::hash::BuildHasher as _;
        let base_ms = mazbri_core::num::millis_u64(self.timings.ttl);
        if base_ms < 20 {
            return self.timings.ttl;
        }
        // Deterministic per-process, per-tenant ±15% jitter (85%..=115% of base TTL)
        // to prevent synchronized expiry storms across tenants.
        let hash = self.jitter_hasher.hash_one(tenant_id);
        let pct = 85 + (hash % 31);
        let jittered_ms = base_ms.saturating_mul(pct) / 100;
        Duration::from_millis(jittered_ms.max(1))
    }
}

struct SecurityCleanupGuard {
    inner: Arc<SecurityCacheInner>,
    tenant_id: Uuid,
    slot_id: u64,
    tx: Arc<watch::Sender<Option<SecurityFetchOutcome>>>,
    sent: bool,
}

impl Drop for SecurityCleanupGuard {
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
            let _ = self.tx.send(Some(SecurityFetchOutcome::StaleEvicted));
        }
    }
}

#[derive(Clone)]
pub struct TenantStatusAndWhitelistCache {
    inner: Arc<SecurityCacheInner>,
}

fn decode_tenant_security_row(row: &PgRow) -> Result<(Uuid, Arc<TenantSecuritySnapshot>), String> {
    let id: Uuid = row
        .try_get("id")
        .map_err(|err| format!("decode tenant id: {err}"))?;
    let code: String = row
        .try_get("tenant_code")
        .map_err(|err| format!("decode tenant_code: {err}"))?;
    let name: String = row
        .try_get("name")
        .map_err(|err| format!("decode name: {err}"))?;
    let enabled: bool = row
        .try_get("enabled")
        .map_err(|err| format!("decode enabled: {err}"))?;
    let token_expiration_secs: Option<i32> = row
        .try_get("token_expiration_secs")
        .map_err(|err| format!("decode token_expiration_secs: {err}"))?;
    let whitelist: Vec<String> = row
        .try_get("whitelist")
        .map_err(|err| format!("decode whitelist: {err}"))?;
    let snapshot = TenantSecuritySnapshot::new(
        code,
        name,
        enabled,
        token_expiration_secs.map(usize::saturating_from),
        &whitelist,
    );
    Ok((id, Arc::new(snapshot)))
}

impl TenantStatusAndWhitelistCache {
    #[must_use]
    pub fn new(db: Arc<PgPool>) -> Self {
        let fetcher: Arc<dyn TenantSecurityFetcher> = Arc::new(PgTenantSecurityFetcher { db });
        Self::with_fetcher(fetcher, SecurityCacheTimings::default())
    }

    fn with_fetcher(
        fetcher: Arc<dyn TenantSecurityFetcher>,
        timings: SecurityCacheTimings,
    ) -> Self {
        Self {
            inner: Arc::new(SecurityCacheInner {
                fetcher,
                entries: moka::sync::Cache::builder()
                    .max_capacity(TENANT_SECURITY_CACHE_MAX_CAPACITY)
                    .build(),
                inflight: Mutex::new(HashMap::new()),
                bg_fetch_semaphore: Arc::new(Semaphore::new(
                    timings.max_concurrent_bg_fetches.max(1),
                )),
                warm_lock: tokio::sync::Mutex::new(()),
                security_epoch_seq: AtomicU64::new(1),
                min_valid_security_epoch: AtomicU64::new(0),
                next_slot_id: AtomicU64::new(1),
                jitter_hasher: std::collections::hash_map::RandomState::new(),
                timings,
            }),
        }
    }

    /// Directly inserts a tenant security snapshot into the in-memory cache with a fresh epoch.
    pub fn cache_snapshot(&self, tenant_id: Uuid, snapshot: TenantSecuritySnapshot) {
        let epoch = self.inner.security_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let fresh_until = Instant::now() + self.inner.jittered_ttl(tenant_id);
        self.inner.entries.insert(
            tenant_id,
            CachedSecurityEntry {
                value: Some(Arc::new(snapshot)),
                fresh_until,
                epoch,
            },
        );
    }

    /// Returns a currently cached, epoch-valid, unexpired snapshot without querying the database.
    #[must_use]
    pub fn peek_valid_snapshot(&self, tenant_id: Uuid) -> Option<Arc<TenantSecuritySnapshot>> {
        let required_epoch = self.inner.min_valid_security_epoch.load(Ordering::Acquire);
        let entry = self.inner.entries.get(&tenant_id)?;
        if entry.epoch >= required_epoch && Instant::now() < entry.fresh_until {
            entry.value
        } else {
            None
        }
    }

    /// Epoch-fenced invalidation: advances `min_valid_security_epoch` (fail-closed) and evicts
    /// all cached and in-flight entries so suspended tenants or removed IPs can never pass.
    pub fn invalidate_all(&self) {
        let seq = self.inner.security_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.inner
            .min_valid_security_epoch
            .fetch_max(seq, Ordering::AcqRel);
        let evicted_txs: Vec<Arc<watch::Sender<Option<SecurityFetchOutcome>>>> = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, slot)| slot.tx).collect()
        };
        for tx in evicted_txs {
            let _ = tx.send(Some(SecurityFetchOutcome::StaleEvicted));
        }
        self.inner.entries.invalidate_all();
    }

    /// Evaluates `enabled` and pre-compiled `whitelist` for an already-loaded snapshot (Fail-Closed on missing IP).
    ///
    /// # Errors
    ///
    /// Returns [`TenantAccessError`] when the tenant is disabled, IP is not whitelisted, or CIDR is malformed.
    pub fn evaluate_snapshot(
        snapshot: &TenantSecuritySnapshot,
        client_ip: Option<IpAddr>,
    ) -> Result<(), TenantAccessError> {
        if !snapshot.enabled {
            return Err(TenantAccessError::Suspended);
        }
        snapshot.evaluate_ip(client_ip)
    }

    /// Preloads or refreshes all tenants' status and active IP whitelists in a single query,
    /// overwriting active entries in-place with epoch fencing before evicting removed entries.
    ///
    /// # Errors
    ///
    /// Returns error message when querying or decoding `tenants` / `ip_whitelist` fails or times out.
    pub async fn warm_all_tenants(&self) -> Result<usize, String> {
        let _warm_guard = self.inner.warm_lock.lock().await;
        let warm_epoch = self.inner.security_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let rows = tokio::time::timeout(
            self.inner.timings.warm_hard_timeout,
            self.inner.fetcher.fetch_all(),
        )
        .await
        .map_err(|_| {
            format!(
                "warm_all_tenants timed out after {}s",
                self.inner.timings.warm_hard_timeout.as_secs()
            )
        })??;

        if warm_epoch < self.inner.min_valid_security_epoch.load(Ordering::Acquire) {
            return Ok(0);
        }

        let mut loaded_ids = HashSet::with_capacity(rows.len());
        for (id, snapshot) in rows {
            let _guard = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if warm_epoch >= self.inner.min_valid_security_epoch.load(Ordering::Acquire)
                && self
                    .inner
                    .entries
                    .get(&id)
                    .is_none_or(|e| e.epoch < warm_epoch)
            {
                let fresh_until = Instant::now() + self.inner.jittered_ttl(id);
                self.inner.entries.insert(
                    id,
                    CachedSecurityEntry {
                        value: Some(snapshot),
                        fresh_until,
                        epoch: warm_epoch,
                    },
                );
            }
            loaded_ids.insert(id);
        }

        self.inner
            .min_valid_security_epoch
            .fetch_max(warm_epoch, Ordering::AcqRel);

        let evicted_txs: Vec<Arc<watch::Sender<Option<SecurityFetchOutcome>>>> = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let stale_ids: Vec<Uuid> = map
                .iter()
                .filter_map(|(id, slot)| (slot.captured_epoch < warm_epoch).then_some(*id))
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|id| map.remove(&id).map(|slot| slot.tx))
                .collect()
        };
        for tx in evicted_txs {
            let _ = tx.send(Some(SecurityFetchOutcome::StaleEvicted));
        }

        let stale_ids: Vec<Uuid> = self
            .inner
            .entries
            .iter()
            .filter_map(|(cached_id, _)| (!loaded_ids.contains(&cached_id)).then_some(*cached_id))
            .collect();
        for stale_id in stale_ids {
            if self
                .inner
                .entries
                .get(&stale_id)
                .is_some_and(|e| e.epoch < warm_epoch)
            {
                self.inner.entries.invalidate(&stale_id);
            }
        }
        Ok(loaded_ids.len())
    }

    /// Loads (with epoch-fenced bounded cache + detached singleflight) and verifies
    /// `tenants.enabled == true` and `ip_whitelist` (strictly fail-closed on timeout/unavailable).
    ///
    /// # Errors
    ///
    /// Returns [`TenantAccessError`] when the tenant does not exist, is disabled, fails IP whitelist,
    /// or the security lookup times out / is unavailable.
    pub async fn verify_tenant_and_ip(
        &self,
        tenant_id: Uuid,
        client_ip: Option<IpAddr>,
    ) -> Result<Arc<TenantSecuritySnapshot>, TenantAccessError> {
        let maybe_snapshot = self.get_snapshot(tenant_id).await?;
        let snapshot = maybe_snapshot.ok_or(TenantAccessError::NotFound)?;
        Self::evaluate_snapshot(&snapshot, client_ip)?;
        Ok(snapshot)
    }

    /// Loads a tenant's security snapshot from the epoch-fenced cache or singleflight DB fallback.
    ///
    /// # Errors
    ///
    /// Returns [`TenantAccessError::Internal`] when the lookup fails or exceeds the cold wait budget.
    pub async fn get_snapshot(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<Arc<TenantSecuritySnapshot>>, TenantAccessError> {
        let required_epoch = self.inner.min_valid_security_epoch.load(Ordering::Acquire);
        if let Some(entry) = self.inner.entries.get(&tenant_id)
            && entry.epoch >= required_epoch
            && Instant::now() < entry.fresh_until
        {
            return Ok(entry.value);
        }

        let deadline = Instant::now() + self.inner.timings.cold_wait_budget;
        for attempt in 0..MAX_SECURITY_EVICTION_RETRIES {
            if attempt > 0 {
                let req_epoch = self.inner.min_valid_security_epoch.load(Ordering::Acquire);
                if let Some(entry) = self.inner.entries.get(&tenant_id)
                    && entry.epoch >= req_epoch
                    && Instant::now() < entry.fresh_until
                {
                    return Ok(entry.value);
                }
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                warn!(
                    tenant_id = %tenant_id,
                    budget_ms = self.inner.timings.cold_wait_budget.as_millis(),
                    "Tenant security lookup wait budget exceeded (fail-closed)"
                );
                return Err(TenantAccessError::Internal(
                    "tenant security verification unavailable".to_string(),
                ));
            };
            let mut rx = self.subscribe_or_spawn(tenant_id);
            match tokio::time::timeout(remaining, rx.wait_for(Option::is_some)).await {
                Err(_elapsed) => {
                    warn!(
                        tenant_id = %tenant_id,
                        budget_ms = self.inner.timings.cold_wait_budget.as_millis(),
                        "Tenant security lookup timed out (fail-closed)"
                    );
                    return Err(TenantAccessError::Internal(
                        "tenant security verification unavailable".to_string(),
                    ));
                }
                Ok(Err(_closed)) => {}
                Ok(Ok(outcome)) => match outcome.as_ref() {
                    Some(SecurityFetchOutcome::Ok(val)) => return Ok(val.clone()),
                    Some(SecurityFetchOutcome::Unavailable) => {
                        return Err(TenantAccessError::Internal(
                            "tenant security verification unavailable".to_string(),
                        ));
                    }
                    Some(SecurityFetchOutcome::StaleEvicted) | None => {}
                },
            }
        }
        Err(TenantAccessError::Internal(
            "tenant security verification unavailable".to_string(),
        ))
    }

    fn subscribe_or_spawn(&self, tenant_id: Uuid) -> watch::Receiver<Option<SecurityFetchOutcome>> {
        let mut evicted_old_tx: Option<Arc<watch::Sender<Option<SecurityFetchOutcome>>>> = None;
        let (slot_id, captured_epoch, tx, rx) = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let required_epoch = self.inner.min_valid_security_epoch.load(Ordering::Acquire);
            if let Some(existing) = map.get(&tenant_id) {
                if existing.captured_epoch >= required_epoch {
                    return existing.tx.subscribe();
                }
                if let Some(old) = map.remove(&tenant_id) {
                    evicted_old_tx = Some(old.tx);
                }
            }
            let slot_id = self.inner.next_slot_id.fetch_add(1, Ordering::Relaxed);
            let captured_epoch = self.inner.security_epoch_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let (tx, rx) = watch::channel(None);
            let tx = Arc::new(tx);
            map.insert(
                tenant_id,
                SecurityInflightSlot {
                    slot_id,
                    captured_epoch,
                    tx: Arc::clone(&tx),
                },
            );
            (slot_id, captured_epoch, tx, rx)
        };
        if let Some(old_tx) = evicted_old_tx {
            let _ = old_tx.send(Some(SecurityFetchOutcome::StaleEvicted));
        }

        let guard = SecurityCleanupGuard {
            inner: Arc::clone(&self.inner),
            tenant_id,
            slot_id,
            tx,
            sent: false,
        };
        let bg_timeout = self.inner.timings.bg_hard_timeout;
        let span = tracing::info_span!(
            parent: None,
            "db.tenant_security_lookup",
            tenant_id = %tenant_id
        );
        tokio::spawn(
            run_security_fetch_task(guard, tenant_id, slot_id, captured_epoch, bg_timeout)
                .instrument(span),
        );
        rx
    }
}

async fn acquire_bg_fetch_permit(
    inner: &SecurityCacheInner,
    tenant_id: Uuid,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match tokio::time::timeout(
        inner.timings.cold_wait_budget,
        Arc::clone(&inner.bg_fetch_semaphore).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(_closed)) => {
            warn!(
                tenant_id = %tenant_id,
                "Tenant security background fetch semaphore closed (fail-closed)"
            );
            None
        }
        Err(_elapsed) => {
            warn!(
                tenant_id = %tenant_id,
                budget_ms = inner.timings.cold_wait_budget.as_millis(),
                "Tenant security background fetch semaphore wait timed out (fail-closed)"
            );
            None
        }
    }
}

async fn run_security_fetch_task(
    mut guard: SecurityCleanupGuard,
    tenant_id: Uuid,
    slot_id: u64,
    captured_epoch: u64,
    bg_timeout: Duration,
) {
    let Some(_permit) = acquire_bg_fetch_permit(&guard.inner, tenant_id).await else {
        finish_security_slot(
            &mut guard,
            tenant_id,
            slot_id,
            SecurityFetchOutcome::Unavailable,
        );
        return;
    };
    let fetcher = Arc::clone(&guard.inner.fetcher);
    match tokio::time::timeout(bg_timeout, fetcher.fetch_single(tenant_id)).await {
        Ok(Ok(snapshot)) => {
            let accepted = {
                let mut map = guard
                    .inner
                    .inflight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let slot_matches = map.get(&tenant_id).is_some_and(|s| s.slot_id == slot_id);
                if slot_matches {
                    map.remove(&tenant_id);
                }
                let epoch_valid =
                    captured_epoch >= guard.inner.min_valid_security_epoch.load(Ordering::Acquire);
                let newer = guard
                    .inner
                    .entries
                    .get(&tenant_id)
                    .is_none_or(|e| e.epoch < captured_epoch);
                if slot_matches && epoch_valid && newer {
                    let fresh_until = Instant::now() + guard.inner.jittered_ttl(tenant_id);
                    guard.inner.entries.insert(
                        tenant_id,
                        CachedSecurityEntry {
                            value: snapshot.clone(),
                            fresh_until,
                            epoch: captured_epoch,
                        },
                    );
                    true
                } else {
                    false
                }
            };
            guard.sent = true;
            let outcome = if accepted {
                SecurityFetchOutcome::Ok(snapshot)
            } else {
                SecurityFetchOutcome::StaleEvicted
            };
            let _ = guard.tx.send(Some(outcome));
        }
        Ok(Err(error)) => {
            warn!(
                tenant_id = %tenant_id,
                error = %error,
                "Tenant security DB lookup failed (fail-closed)"
            );
            finish_security_slot(
                &mut guard,
                tenant_id,
                slot_id,
                SecurityFetchOutcome::Unavailable,
            );
        }
        Err(_elapsed) => {
            warn!(
                tenant_id = %tenant_id,
                timeout_ms = bg_timeout.as_millis(),
                "Tenant security background DB lookup timed out (fail-closed)"
            );
            finish_security_slot(
                &mut guard,
                tenant_id,
                slot_id,
                SecurityFetchOutcome::Unavailable,
            );
        }
    }
}

fn finish_security_slot(
    guard: &mut SecurityCleanupGuard,
    tenant_id: Uuid,
    slot_id: u64,
    outcome: SecurityFetchOutcome,
) {
    {
        let mut map = guard
            .inner
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.get(&tenant_id).is_some_and(|s| s.slot_id == slot_id) {
            map.remove(&tenant_id);
        }
    }
    guard.sent = true;
    let _ = guard.tx.send(Some(outcome));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(enabled: bool, whitelist: &[&str]) -> TenantSecuritySnapshot {
        let raw: Vec<String> = whitelist.iter().map(|s| (*s).to_string()).collect();
        TenantSecuritySnapshot::new(
            "TENANT01".into(),
            "Tenant One".into(),
            enabled,
            Some(1800),
            &raw,
        )
    }

    #[test]
    fn disabled_tenant_is_rejected() {
        let snap = sample_snapshot(false, &[]);
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, None),
            Err(TenantAccessError::Suspended)
        );
    }

    #[tokio::test]
    async fn security_cache_singleflight_epoch_fence_and_fail_closed_timeout() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        struct MockSecurityFetcher {
            started: Arc<Notify>,
            gate: Arc<Notify>,
            calls: Arc<AtomicUsize>,
        }

        impl TenantSecurityFetcher for MockSecurityFetcher {
            fn fetch_single(&self, _tenant_id: Uuid) -> SecuritySingleFetchFuture {
                let started = Arc::clone(&self.started);
                let gate = Arc::clone(&self.gate);
                let calls = Arc::clone(&self.calls);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        started.notify_one();
                        gate.notified().await;
                        return Ok(Some(Arc::new(sample_snapshot(true, &[]))));
                    }
                    // After invalidation, tenant is suspended.
                    Ok(Some(Arc::new(sample_snapshot(false, &[]))))
                })
            }

            fn fetch_all(&self) -> SecurityWarmFetchFuture {
                Box::pin(async { Err("db unavailable".to_string()) })
            }
        }

        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let cache = TenantStatusAndWhitelistCache::with_fetcher(
            Arc::new(MockSecurityFetcher {
                started: Arc::clone(&started),
                gate: Arc::clone(&gate),
                calls: Arc::clone(&calls),
            }),
            SecurityCacheTimings {
                cold_wait_budget: Duration::from_millis(300),
                ..SecurityCacheTimings::default()
            },
        );
        let tenant = Uuid::from_u128(6201);

        // Slow fetch crossing invalidate_all() must not allow suspended tenant.
        let handle = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.verify_tenant_and_ip(tenant, None).await })
        };
        started.notified().await;
        cache.invalidate_all();
        gate.notify_one();
        let res = handle.await.expect("join");
        assert_eq!(res.unwrap_err(), TenantAccessError::Suspended);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn semaphore_waits_within_cold_budget_for_burst_cold_tenants() {
        struct FastDelayedFetcher;
        impl TenantSecurityFetcher for FastDelayedFetcher {
            fn fetch_single(&self, _tenant_id: Uuid) -> SecuritySingleFetchFuture {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    Ok(Some(Arc::new(sample_snapshot(true, &[]))))
                })
            }
            fn fetch_all(&self) -> SecurityWarmFetchFuture {
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        // Only 2 permits, but 6 distinct tenants arrive concurrently; all must wait and succeed.
        let cache = TenantStatusAndWhitelistCache::with_fetcher(
            Arc::new(FastDelayedFetcher),
            SecurityCacheTimings {
                cold_wait_budget: Duration::from_millis(300),
                max_concurrent_bg_fetches: 2,
                ..SecurityCacheTimings::default()
            },
        );
        let mut handles = Vec::new();
        for i in 1_u128..=6 {
            let c = cache.clone();
            handles.push(tokio::spawn(async move {
                c.get_snapshot(Uuid::from_u128(i)).await
            }));
        }
        for h in handles {
            let snap = h
                .await
                .expect("join")
                .expect("burst tenant should wait and succeed")
                .expect("snapshot present");
            assert!(snap.enabled);
        }
    }

    #[test]
    fn whitelist_enforces_cidr_and_fails_closed_when_ip_missing() {
        let snap = sample_snapshot(true, &["10.99.0.0/16", "2001:db8::/32"]);
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, None),
            Err(TenantAccessError::IpForbidden("missing_client_ip".into()))
        );
        let denied_ip: IpAddr = "203.0.113.5".parse().unwrap();
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, Some(denied_ip)),
            Err(TenantAccessError::IpForbidden("203.0.113.5".into()))
        );
        let allowed_ip: IpAddr = "10.99.4.12".parse().unwrap();
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, Some(allowed_ip)),
            Ok(())
        );
        let mapped_v6: IpAddr = "::ffff:10.99.8.9".parse().unwrap();
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, Some(mapped_v6)),
            Ok(())
        );
        let allowed_v6: IpAddr = "2001:db8:abcd::1".parse().unwrap();
        assert_eq!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&snap, Some(allowed_v6)),
            Ok(())
        );
    }

    #[test]
    fn malformed_cidr_fails_closed_with_internal_error_and_single_sql_joins_whitelist() {
        let bad = sample_snapshot(true, &["not-a-cidr"]);
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        assert!(matches!(
            TenantStatusAndWhitelistCache::evaluate_snapshot(&bad, Some(ip)),
            Err(TenantAccessError::Internal(_))
        ));
        assert!(SELECT_SINGLE_TENANT_SECURITY_SQL.contains("FROM ip_whitelist w"));
        assert!(SELECT_SINGLE_TENANT_SECURITY_SQL.contains("WHERE t.id = $1"));
    }

    #[test]
    fn security_cache_ttl_jitter_stays_within_bounds_and_varies() {
        struct NoopFetcher;
        impl TenantSecurityFetcher for NoopFetcher {
            fn fetch_single(&self, _tenant_id: Uuid) -> SecuritySingleFetchFuture {
                Box::pin(async { Ok(None) })
            }
            fn fetch_all(&self) -> SecurityWarmFetchFuture {
                Box::pin(async { Ok(Vec::new()) })
            }
        }
        let cache = TenantStatusAndWhitelistCache::with_fetcher(
            Arc::new(NoopFetcher),
            SecurityCacheTimings {
                ttl: Duration::from_secs(300),
                ..SecurityCacheTimings::default()
            },
        );
        let mut distinct = HashSet::new();
        for i in 1_u128..=64 {
            let ttl = cache.inner.jittered_ttl(Uuid::from_u128(i));
            assert!(ttl >= Duration::from_secs(255), "ttl too low: {ttl:?}");
            assert!(ttl <= Duration::from_secs(345), "ttl too high: {ttl:?}");
            distinct.insert(ttl);
        }
        assert!(
            distinct.len() > 1,
            "expected jittered TTLs to vary across tenants"
        );
    }

    #[test]
    fn cache_snapshot_and_peek_valid_snapshot_respect_invalidation() {
        struct NoopFetcher;
        impl TenantSecurityFetcher for NoopFetcher {
            fn fetch_single(&self, _tenant_id: Uuid) -> SecuritySingleFetchFuture {
                Box::pin(async { Ok(None) })
            }
            fn fetch_all(&self) -> SecurityWarmFetchFuture {
                Box::pin(async { Ok(Vec::new()) })
            }
        }
        let cache = TenantStatusAndWhitelistCache::with_fetcher(
            Arc::new(NoopFetcher),
            SecurityCacheTimings::default(),
        );
        let tenant_id = Uuid::new_v4();
        cache.cache_snapshot(tenant_id, sample_snapshot(true, &[]));
        assert!(cache.peek_valid_snapshot(tenant_id).is_some());
        cache.invalidate_all();
        assert!(cache.peek_valid_snapshot(tenant_id).is_none());
    }
}
