//! Token cache with cancellation-safe singleflight, shared by production and probe paths.

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::watch;

const DEFAULT_LEADER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const SOFT_REFRESH_RETRY_BACKOFF: Duration = Duration::from_secs(3);

type FlightPayload<V> = Option<Result<V, String>>;
type FlightReceiver<V> = watch::Receiver<FlightPayload<V>>;
type FlightSender<V> = watch::Sender<FlightPayload<V>>;

struct LeaderCleanupGuard<'a, K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    in_flight: &'a Mutex<HashMap<K, FlightReceiver<V>>>,
    key: K,
    tx: Option<FlightSender<V>>,
}

impl<K, V> LeaderCleanupGuard<'_, K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    fn finish(&mut self, outcome: Result<V, String>) {
        self.in_flight.lock().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
    }
}

impl<K, V> Drop for LeaderCleanupGuard<'_, K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.in_flight.lock().remove(&self.key);
            let _ = tx.send(Some(Err("singleflight leader task aborted".to_string())));
        }
    }
}

struct GroupInner<K, V> {
    in_flight: Mutex<HashMap<K, FlightReceiver<V>>>,
    leader_timeout: Duration,
}

/// Cancellation-safe singleflight group: the leader executes inside an independent
/// `tokio::spawn` task bounded by `leader_timeout`, so cancelling one short-deadline
/// caller never aborts the in-flight fetch or strands concurrent waiters.
pub struct Group<K, V> {
    inner: Arc<GroupInner<K, V>>,
}

impl<K, V> Group<K, V>
where
    K: std::hash::Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_LEADER_FETCH_TIMEOUT)
    }

    #[must_use]
    pub fn with_timeout(leader_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(GroupInner {
                in_flight: Mutex::new(HashMap::new()),
                leader_timeout: leader_timeout.max(Duration::from_millis(10)),
            }),
        }
    }

    fn spawn_leader_locked<F, Fut>(
        &self,
        map: &mut HashMap<K, FlightReceiver<V>>,
        key: &K,
        f: F,
    ) -> FlightReceiver<V>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, String>> + Send + 'static,
    {
        let (tx, rx) = watch::channel(None);
        map.insert(key.clone(), rx.clone());
        let group_inner = Arc::clone(&self.inner);
        let owned_key = key.clone();
        let leader_fut = f();
        tokio::spawn(async move {
            let mut guard = LeaderCleanupGuard {
                in_flight: &group_inner.in_flight,
                key: owned_key,
                tx: Some(tx),
            };
            let res = match tokio::time::timeout(group_inner.leader_timeout, leader_fut).await {
                Ok(res) => res,
                Err(_) => Err(format!(
                    "token fetch timed out after {}ms",
                    group_inner.leader_timeout.as_millis()
                )),
            };
            guard.finish(res);
        });
        rx
    }

    /// 若 `key` 尚无在途任务，在锁内同步执行 `f()`、登记 `watch::Receiver` 并启动后台 Leader 任务，不等待结果。
    pub fn spawn_if_absent<F, Fut>(&self, key: &K, f: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, String>> + Send + 'static,
    {
        let mut map = self.inner.in_flight.lock();
        if map.contains_key(key) {
            return false;
        }
        let _ = self.spawn_leader_locked(&mut map, key, f);
        true
    }

    /// # Errors
    ///
    /// Returns an error if the leader task fails, times out, or aborts.
    pub async fn work<F, Fut>(&self, key: &K, f: F) -> Result<V, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, String>> + Send + 'static,
    {
        let mut rx = {
            let mut map = self.inner.in_flight.lock();
            if let Some(existing) = map.get(key) {
                existing.clone()
            } else {
                self.spawn_leader_locked(&mut map, key, f)
            }
        };

        loop {
            if let Some(ref res) = *rx.borrow_and_update() {
                return res.clone();
            }
            if rx.changed().await.is_err() {
                if let Some(ref res) = *rx.borrow() {
                    return res.clone();
                }
                return Err("singleflight leader task aborted".to_string());
            }
        }
    }
}

impl<K, V> Default for Group<K, V>
where
    K: std::hash::Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct CachedToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// [`TokenCache::evict_if_current_gated`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleEvict {
    /// 缓存仍是被拒令牌，预算放行，已作废。
    Evicted,
    /// 缓存仍是被拒令牌，预算不放行，未作废。
    Denied,
    /// 缓存已换新或已被并发请求作废。
    Superseded,
}

struct CacheEntry {
    token: CachedToken,
    inserted_at: Instant,
    ttl_secs: u64,
    hard_skew: Duration,
}

impl CacheEntry {
    fn new(
        token: CachedToken,
        inserted_at: Instant,
        now_utc: DateTime<Utc>,
        hard_skew: Duration,
    ) -> Self {
        let delta_ms = (token.expires_at - now_utc).num_milliseconds();
        let ttl_secs = if delta_ms <= 0 {
            0
        } else {
            u64::try_from(delta_ms).unwrap_or(0).div_ceil(1_000)
        };
        Self {
            token,
            inserted_at,
            ttl_secs,
            hard_skew,
        }
    }

    fn remaining_mono(&self, now_mono: Instant) -> Duration {
        Duration::from_secs(self.ttl_secs)
            .saturating_sub(now_mono.saturating_duration_since(self.inserted_at))
    }

    fn soft_lead(&self) -> Duration {
        soft_lead_for(self.ttl_secs, self.hard_skew)
    }

    fn is_hard_fresh(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        let chrono_hard =
            chrono::Duration::from_std(self.hard_skew).unwrap_or(chrono::Duration::MAX);
        self.token.expires_at > now_utc + chrono_hard
            && self.remaining_mono(now_mono) > self.hard_skew
    }

    fn is_soft_fresh(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        let soft_lead = self.soft_lead();
        let chrono_soft = chrono::Duration::from_std(soft_lead).unwrap_or(chrono::Duration::MAX);
        self.token.expires_at > now_utc + chrono_soft && self.remaining_mono(now_mono) > soft_lead
    }
}

fn soft_lead_for(ttl_secs: u64, hard_skew: Duration) -> Duration {
    let hard_secs = hard_skew.as_secs();
    let usable_secs = ttl_secs.saturating_sub(hard_secs);
    let extra_secs = hard_secs.min(usable_secs / 2);
    hard_skew.saturating_add(Duration::from_secs(extra_secs))
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CacheEntry>,
    generations: HashMap<String, u64>,
    soft_retry_after: HashMap<String, Instant>,
}

struct SoftRefreshRetryGuard {
    inner: Arc<TokenCacheInner>,
    key: String,
    armed: bool,
}

impl SoftRefreshRetryGuard {
    fn new(inner: Arc<TokenCacheInner>, key: String) -> Self {
        Self {
            inner,
            key,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SoftRefreshRetryGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let retry_at = Instant::now() + SOFT_REFRESH_RETRY_BACKOFF;
        self.inner
            .state
            .write()
            .soft_retry_after
            .insert(self.key.clone(), retry_at);
    }
}

struct TokenCacheInner {
    state: RwLock<CacheState>,
    flight_group: Group<String, CachedToken>,
    refresh_skew: Duration,
}

impl TokenCacheInner {
    fn store_if_current_gen(&self, key: &str, start_gen: u64, new_cached: CachedToken) {
        let now_utc = Utc::now();
        let now_mono = Instant::now();
        let mut guard = self.state.write();
        let cur_gen = guard.generations.get(key).copied().unwrap_or(0);
        if cur_gen == start_gen {
            let entry = CacheEntry::new(new_cached, now_mono, now_utc, self.refresh_skew);
            guard.entries.insert(key.to_string(), entry);
            guard.soft_retry_after.remove(key);
        }
    }
}

/// 进程内令牌缓存：命中未过期（扣除提前量）的令牌直接返回，临近过期进入软刷新窗口时非阻塞后台续期，
/// 硬过期时经取消安全的 singleflight 换票。
pub struct TokenCache {
    inner: Arc<TokenCacheInner>,
}

impl TokenCache {
    /// `refresh_skew`：令牌剩余有效期不足该值即视为过期（来自运行时配置）。
    #[must_use]
    pub fn new(refresh_skew: Duration) -> Self {
        Self::with_fetch_timeout(refresh_skew, DEFAULT_LEADER_FETCH_TIMEOUT)
    }

    #[must_use]
    pub fn with_fetch_timeout(refresh_skew: Duration, fetch_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(TokenCacheInner {
                state: RwLock::new(CacheState::default()),
                flight_group: Group::with_timeout(fetch_timeout),
                refresh_skew,
            }),
        }
    }

    /// 提前视为过期的余量。
    #[must_use]
    pub fn refresh_skew(&self) -> Duration {
        self.inner.refresh_skew
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_token<F, Fut>(&self, cache_key: &str, fetch_fn: F) -> Result<String, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CachedToken, String>> + Send + 'static,
    {
        self.get_token_timed(cache_key, fetch_fn)
            .await
            .map(|(token, _)| token)
    }

    fn spawn_soft_refresh<F, Fut>(&self, cache_key: &str, fetch_fn: F)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CachedToken, String>> + Send + 'static,
    {
        let key_lookup = cache_key.to_string();
        let key_owned = cache_key.to_string();
        let inner = Arc::clone(&self.inner);
        let _ = self.inner.flight_group.spawn_if_absent(&key_lookup, || {
            let fetch_fut = fetch_fn();
            async move {
                let mut retry_guard =
                    SoftRefreshRetryGuard::new(Arc::clone(&inner), key_owned.clone());
                let start_gen = {
                    let now_utc = Utc::now();
                    let now_mono = Instant::now();
                    let guard = inner.state.read();
                    if let Some(entry) = guard.entries.get(&key_owned)
                        && entry.is_soft_fresh(now_utc, now_mono)
                    {
                        retry_guard.disarm();
                        return Ok(entry.token.clone());
                    }
                    guard.generations.get(&key_owned).copied().unwrap_or(0)
                };

                let new_cached = fetch_fut.await?;
                inner.store_if_current_gen(&key_owned, start_gen, new_cached.clone());
                retry_guard.disarm();
                Ok(new_cached)
            }
        });
    }

    /// 获取令牌并返回因未命中缓存而在外部换票请求上等待的真实时长（缓存命中或软刷新命中时为 0）。
    ///
    /// 仅由后台 Leader 任务按 `generation` 单点写入缓存条目，杜绝慢速 Follower 回写被驱逐的脏令牌。
    ///
    /// # Errors
    ///
    /// 换票请求或响应解析失败时返回错误。
    pub async fn get_token_timed<F, Fut>(
        &self,
        cache_key: &str,
        fetch_fn: F,
    ) -> Result<(String, Duration), String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CachedToken, String>> + Send + 'static,
    {
        self.get_token_timed_with_lead(cache_key, Duration::ZERO, fetch_fn)
            .await
    }

    /// 带提前续票窗口的令牌获取（用于 `ws_unary` 预热保活）。
    ///
    /// 当 `extra_lead > 0` 且当前已缓存令牌剩余寿命已落入 `soft_lead + extra_lead`
    /// （且总有效期大于该窗口）时，保留旧令牌继续零阻塞服务业务流量，同时同步通过
    /// `singleflight` 拉取新令牌并原子更新缓存，返回新令牌以便预热新 `PoolKey`。
    ///
    /// # Errors
    ///
    /// 换票请求或响应解析失败时返回错误。
    pub async fn get_token_timed_with_lead<F, Fut>(
        &self,
        cache_key: &str,
        extra_lead: Duration,
        fetch_fn: F,
    ) -> Result<(String, Duration), String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CachedToken, String>> + Send + 'static,
    {
        let soft_hit = {
            let now_utc = Utc::now();
            let now_mono = Instant::now();
            let guard = self.inner.state.read();
            if let Some(entry) = guard.entries.get(cache_key)
                && entry.is_hard_fresh(now_utc, now_mono)
            {
                let soft_lead = entry.soft_lead();
                let remaining = entry.remaining_mono(now_mono);
                let preempt_lead = soft_lead.saturating_add(extra_lead);
                let need_sync_preempt = !extra_lead.is_zero()
                    && Duration::from_secs(entry.ttl_secs) > preempt_lead
                    && remaining <= preempt_lead;
                if need_sync_preempt {
                    None
                } else {
                    let needs_soft_refresh = soft_lead > entry.hard_skew
                        && remaining <= soft_lead
                        && guard
                            .soft_retry_after
                            .get(cache_key)
                            .is_none_or(|until| now_mono >= *until);
                    Some((entry.token.token.clone(), needs_soft_refresh))
                }
            } else {
                None
            }
        };

        if let Some((token, needs_soft_refresh)) = soft_hit {
            if needs_soft_refresh {
                self.spawn_soft_refresh(cache_key, fetch_fn);
            }
            return Ok((token, Duration::ZERO));
        }

        let wait_started = Instant::now();
        let key_lookup = cache_key.to_string();
        let key_owned = cache_key.to_string();
        let inner = Arc::clone(&self.inner);
        let cached = self
            .inner
            .flight_group
            .work(&key_lookup, || {
                let fetch_fut = fetch_fn();
                async move {
                    let start_gen = {
                        let now_utc = Utc::now();
                        let now_mono = Instant::now();
                        let guard = inner.state.read();
                        if let Some(entry) = guard.entries.get(&key_owned)
                            && entry.is_hard_fresh(now_utc, now_mono)
                        {
                            let preempt_lead = entry.soft_lead().saturating_add(extra_lead);
                            let still_fresh = extra_lead.is_zero()
                                || Duration::from_secs(entry.ttl_secs) <= preempt_lead
                                || entry.remaining_mono(now_mono) > preempt_lead;
                            if still_fresh {
                                return Ok(entry.token.clone());
                            }
                        }
                        guard.generations.get(&key_owned).copied().unwrap_or(0)
                    };

                    let new_cached = fetch_fut.await?;
                    inner.store_if_current_gen(&key_owned, start_gen, new_cached.clone());
                    Ok(new_cached)
                }
            })
            .await?;
        let waited = wait_started.elapsed();
        Ok((cached.token, waited))
    }

    /// 认证被拒后的「作废令牌」决策（原子，写锁内完成）。
    pub async fn evict_if_current_gated(
        &self,
        cache_key: &str,
        failed: &str,
        gate: impl FnOnce() -> bool,
    ) -> StaleEvict {
        let decision = {
            let mut guard = self.inner.state.write();
            match guard.entries.get(cache_key) {
                Some(entry)
                    if bool::from(entry.token.token.as_bytes().ct_eq(failed.as_bytes())) =>
                {
                    if gate() {
                        guard.entries.remove(cache_key);
                        guard.soft_retry_after.remove(cache_key);
                        let next_gen = guard
                            .generations
                            .get(cache_key)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1);
                        guard.generations.insert(cache_key.to_string(), next_gen);
                        StaleEvict::Evicted
                    } else {
                        StaleEvict::Denied
                    }
                }
                _ => StaleEvict::Superseded,
            }
        };
        tokio::task::consume_budget().await;
        decision
    }

    /// 仅当缓存中的令牌仍是 `failed` 时删除，返回是否删除（常量时间比较）。
    pub async fn evict_if_current(&self, cache_key: &str, failed: &str) -> bool {
        self.evict_if_current_gated(cache_key, failed, || true)
            .await
            == StaleEvict::Evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn token(t: &str, ttl_secs: i64) -> CachedToken {
        CachedToken {
            token: t.into(),
            expires_at: Utc::now() + chrono::Duration::seconds(ttl_secs),
        }
    }

    async fn seed(cache: &TokenCache, key: &str, t: CachedToken) {
        let want = t.token.clone();
        let got = cache.get_token(key, || async move { Ok(t) }).await.unwrap();
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn evict_if_current_only_removes_matching_token() {
        let cache = TokenCache::new(Duration::from_secs(30));
        seed(&cache, "k", token("A", 600)).await;
        assert!(
            !cache.evict_if_current("k", "B").await,
            "缓存为 A、传入 B 不删"
        );
        assert!(
            cache.evict_if_current("k", "A").await,
            "缓存为 A、传入 A 删除"
        );
        assert!(!cache.evict_if_current("k", "A").await, "缓存为空不删");
    }

    #[tokio::test]
    async fn concurrent_evict_then_get_fetches_once() {
        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        seed(&cache, "k", token("A", 600)).await;
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            let fetches = fetches.clone();
            joins.push(tokio::spawn(async move {
                cache.evict_if_current("k", "A").await;
                cache
                    .get_token("k", || async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(token("B", 600))
                    })
                    .await
                    .unwrap()
            }));
        }
        for j in joins {
            assert_eq!(j.await.unwrap(), "B");
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refresh_skew_from_config_decides_freshness() {
        let cache = TokenCache::new(Duration::from_secs(30));
        seed(&cache, "near", token("OLD", 29)).await;
        let got = cache
            .get_token("near", || async { Ok(token("NEW", 600)) })
            .await
            .unwrap();
        assert_eq!(got, "NEW", "剩余 29s < skew 30s 触发换票");

        seed(&cache, "far", token("KEEP", 31)).await;
        let got = cache
            .get_token("far", || async { Ok(token("NEW", 600)) })
            .await
            .unwrap();
        assert_eq!(got, "KEEP", "剩余 31s > skew 30s 命中缓存");
        assert_eq!(cache.refresh_skew(), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn cancelling_short_timeout_caller_does_not_drop_singleflight_for_peers() {
        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        let fetches = Arc::new(AtomicUsize::new(0));

        // Caller 1 initiates a 150ms token fetch, but cancels after 30ms.
        let c1 = Arc::clone(&cache);
        let f1 = Arc::clone(&fetches);
        let caller1 = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(30),
                c1.get_token("shared-key", move || async move {
                    f1.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    Ok(token("FRESH-TOK", 600))
                }),
            )
            .await
        });

        // Give caller 1 a moment to become the singleflight leader, then launch 10 followers.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut followers = Vec::new();
        for _ in 0..10 {
            let cf = Arc::clone(&cache);
            let ff = Arc::clone(&fetches);
            followers.push(tokio::spawn(async move {
                cf.get_token("shared-key", move || async move {
                    ff.fetch_add(1, Ordering::SeqCst);
                    Ok(token("UNEXPECTED", 600))
                })
                .await
            }));
        }

        assert!(
            caller1.await.expect("join c1").is_err(),
            "caller 1 timed out"
        );
        for f in followers {
            let res = f.await.expect("join follower");
            assert_eq!(res.as_deref(), Ok("FRESH-TOK"));
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Subsequent call hits the populated cache entry immediately.
        let hit = cache
            .get_token_timed("shared-key", || async { Err("must hit cache".into()) })
            .await
            .expect("cache hit");
        assert_eq!(hit.0, "FRESH-TOK");
        assert_eq!(hit.1, Duration::ZERO);
    }

    #[test]
    fn soft_lead_calculation_matches_spec_cases() {
        assert_eq!(
            soft_lead_for(3600, Duration::from_secs(30)),
            Duration::from_secs(60)
        );
        assert_eq!(
            soft_lead_for(1800, Duration::from_secs(30)),
            Duration::from_secs(60)
        );
        assert_eq!(
            soft_lead_for(40, Duration::from_secs(30)),
            Duration::from_secs(35)
        );
        assert_eq!(
            soft_lead_for(31, Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            soft_lead_for(20, Duration::from_secs(5)),
            Duration::from_secs(10)
        );
    }

    fn age_entry_into_window(cache: &TokenCache, key: &str, remaining_secs: u64) {
        let mut guard = cache.inner.state.write();
        let entry = guard.entries.get_mut(key).expect("seeded entry");
        let elapsed_secs = entry.ttl_secs.saturating_sub(remaining_secs);
        entry.inserted_at = Instant::now()
            .checked_sub(Duration::from_secs(elapsed_secs))
            .expect("monotonic instant subtraction");
        entry.token.expires_at =
            Utc::now() + chrono::Duration::seconds(i64::try_from(remaining_secs).unwrap());
    }

    #[tokio::test]
    async fn soft_refresh_updates_in_background_without_blocking_callers() {
        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        seed(&cache, "k", token("T1", 1800)).await;
        // Move remaining lifetime to 45s -> inside (30s, 60s] soft refresh window.
        age_entry_into_window(&cache, "k", 45);

        let fetches = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let fetches = Arc::clone(&fetches);
            joins.push(tokio::spawn(async move {
                cache
                    .get_token_timed("k", move || async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        Ok(token("T2", 1800))
                    })
                    .await
                    .unwrap()
            }));
        }
        for j in joins {
            let (tok, waited) = j.await.unwrap();
            assert_eq!(
                tok, "T1",
                "callers in soft window return current token immediately"
            );
            assert_eq!(waited, Duration::ZERO);
        }
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "only one background refresh spawned"
        );

        // Wait for background refresh to complete, then verify cache now serves T2.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (tok, waited) = cache
                .get_token_timed("k", || async { Err("unexpected fetch".into()) })
                .await
                .unwrap();
            if tok == "T2" {
                assert_eq!(waited, Duration::ZERO);
                break;
            }
            assert!(Instant::now() < deadline, "background refresh did not land");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn hard_expiry_joins_inflight_soft_refresh_leader() {
        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        seed(&cache, "k", token("T1", 1800)).await;
        age_entry_into_window(&cache, "k", 45);

        let fetches = Arc::new(AtomicUsize::new(0));
        let f_soft = Arc::clone(&fetches);
        let (tok, waited) = cache
            .get_token_timed("k", move || async move {
                f_soft.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(token("T2", 1800))
            })
            .await
            .unwrap();
        assert_eq!(tok, "T1");
        assert_eq!(waited, Duration::ZERO);

        // Push entry across the hard skew boundary while soft refresh is still in-flight.
        age_entry_into_window(&cache, "k", 10);
        let f_hard = Arc::clone(&fetches);
        let (tok2, waited2) = cache
            .get_token_timed("k", move || async move {
                f_hard.fetch_add(1, Ordering::SeqCst);
                Ok(token("UNEXPECTED", 1800))
            })
            .await
            .unwrap();
        assert_eq!(tok2, "T2");
        assert!(!waited2.is_zero());
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn soft_refresh_error_and_panic_enforce_backoff_and_evict_clears_it() {
        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        seed(&cache, "err-key", token("T1", 1800)).await;
        age_entry_into_window(&cache, "err-key", 45);

        let fetches = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fetches);
        let (tok, waited) = cache
            .get_token_timed("err-key", move || async move {
                f1.fetch_add(1, Ordering::SeqCst);
                Err("upstream 500".into())
            })
            .await
            .unwrap();
        assert_eq!(tok, "T1");
        assert_eq!(waited, Duration::ZERO);

        // Wait until backoff is recorded and in-flight clears.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cache
            .inner
            .state
            .read()
            .soft_retry_after
            .contains_key("err-key")
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Subsequent call during backoff must not spawn another soft refresh.
        let f2 = Arc::clone(&fetches);
        let (tok2, _) = cache
            .get_token_timed("err-key", move || async move {
                f2.fetch_add(1, Ordering::SeqCst);
                Ok(token("T2", 1800))
            })
            .await
            .unwrap();
        assert_eq!(tok2, "T1");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Eviction must clear soft_retry_after.
        assert!(cache.evict_if_current("err-key", "T1").await);
        assert!(
            !cache
                .inner
                .state
                .read()
                .soft_retry_after
                .contains_key("err-key")
        );

        // Panic inside soft refresh task also records backoff via RAII drop guard.
        seed(&cache, "panic-key", token("P1", 1800)).await;
        age_entry_into_window(&cache, "panic-key", 45);
        let (ptok, _) = cache
            .get_token_timed("panic-key", || async {
                panic!("simulated soft refresh panic");
            })
            .await
            .unwrap();
        assert_eq!(ptok, "P1");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cache
            .inner
            .state
            .read()
            .soft_retry_after
            .contains_key("panic-key")
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
