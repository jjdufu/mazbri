use crate::num::SaturatingFrom;
use crate::redis::config::RedisConfig;
use crate::redis::error::{RedisError, Result};
use crate::redis::keys::{
    billing_balance_invalidation_channel, billing_balance_key, cache_l1_invalidation_channel,
    cbpro_singleflight_key, cbpro_snapshot_key, fallback_key, nonce_bucket_key, permission_key,
    rate_limit_key, sha256_hex, tenant_idempotency_key,
};
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use redis::aio::MultiplexedConnection;
use redis::cluster::ClusterClientBuilder;
use redis::cluster_async::ClusterConnection;
use redis::io::tcp::TcpSettings;
#[cfg(not(target_family = "wasm"))]
use redis::io::tcp::socket2::TcpKeepalive;
use redis::{AsyncCommands, AsyncConnectionConfig, IntoConnectionInfo};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;
use uuid::Uuid;

const MAX_POOL_SIZE: usize = 256;
const NO_STRIKE_SENTINEL_MS: u64 = u64::MAX;
const SLOT_EVICT_STRIKES: u32 = 2;
const SLOT_REPLACE_RETRY_BACKOFF_MS: u64 = 300;
const MAX_CONCURRENT_SLOT_REPLACES: usize = 4;
const MIN_STRIKE_DECAY_IDLE_MS: u64 = 65_000;
const MIN_POOL_TCP_USER_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_POOL_TCP_USER_TIMEOUT: Duration = Duration::from_millis(2_000);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_CONCURRENCY: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplaceReason {
    Timeout,
    Broken,
}

/// Nonce 防重放 Hash 分桶粒度（秒）：基于已验签的 `envelope.timestamp` 分桶，
/// 避免跨窗重放的同时控制单桶大小（防止 Big-Key 删除停顿）。
pub const NONCE_BUCKET_SECS: i64 = 60;

/// 原子占坑：仅在 Hash 中插入新 field 时首次设置桶 TTL（`EXPIRE ... NX`）。
static NONCE_BUCKET_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r"
local added = redis.call('HSETNX', KEYS[1], ARGV[1], '1')
if added == 1 then
    redis.call('EXPIRE', KEYS[1], tonumber(ARGV[2]), 'NX')
end
return added
",
    )
});

#[derive(Clone)]
enum InnerConnection {
    Standalone(MultiplexedConnection),
    Cluster(ClusterConnection),
}

impl redis::aio::ConnectionLike for InnerConnection {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        match self {
            InnerConnection::Standalone(conn) => conn.req_packed_command(cmd),
            InnerConnection::Cluster(conn) => conn.req_packed_command(cmd),
        }
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        match self {
            InnerConnection::Standalone(conn) => conn.req_packed_commands(cmd, offset, count),
            InnerConnection::Cluster(conn) => conn.req_packed_commands(cmd, offset, count),
        }
    }

    fn get_db(&self) -> i64 {
        match self {
            InnerConnection::Standalone(conn) => conn.get_db(),
            InnerConnection::Cluster(conn) => conn.get_db(),
        }
    }
}

#[derive(Clone, Copy)]
struct PickedSlot {
    idx: usize,
    epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplaceStart {
    InFlight,
    BackoffActive,
    AlreadyUpgraded,
}

struct SlotHealth {
    epoch: u64,
    timeout_strikes: u32,
    last_strike_ms: u64,
    retry_after_ms: u64,
    replacing: bool,
}

struct SlotControl {
    /// 冷路径（超时记账、断连摘除、换槽抢占与提交、非零归零）唯一状态临界区。
    health: Mutex<SlotHealth>,
    /// 稳态快路径只读镜像（严格在 `health.lock()` 内同步更新）：
    /// `!replacing && timeout_strikes < SLOT_EVICT_STRIKES`
    healthy_mirror: AtomicBool,
    /// `timeout_strikes > 0`
    has_strikes_mirror: AtomicBool,
    /// `replacing`
    replacing_mirror: AtomicBool,
    /// 当前在该槽位上执行中的业务命令数（后台 30s keepalive PING 不计入）。
    in_flight: AtomicUsize,
    /// 单槽池断连重试等待唤醒器。
    replace_notify: Notify,
}

impl SlotControl {
    fn new() -> Self {
        Self {
            health: Mutex::new(SlotHealth {
                epoch: 0,
                timeout_strikes: 0,
                last_strike_ms: NO_STRIKE_SENTINEL_MS,
                retry_after_ms: 0,
                replacing: false,
            }),
            healthy_mirror: AtomicBool::new(true),
            has_strikes_mirror: AtomicBool::new(false),
            replacing_mirror: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            replace_notify: Notify::new(),
        }
    }

    fn record_success(&self, epoch: u64) {
        if !self.has_strikes_mirror.load(Ordering::Acquire) {
            return;
        }
        let mut h = self.health.lock();
        if h.epoch == epoch {
            h.timeout_strikes = 0;
            h.last_strike_ms = NO_STRIKE_SENTINEL_MS;
            self.has_strikes_mirror.store(false, Ordering::Release);
            self.healthy_mirror.store(!h.replacing, Ordering::Release);
        }
    }

    fn record_timeout(
        &self,
        epoch: u64,
        now_ms: u64,
        dedup_window_ms: u64,
        strike_decay_idle_ms: u64,
    ) -> bool {
        let mut h = self.health.lock();
        if h.epoch != epoch {
            return false;
        }
        if h.last_strike_ms != NO_STRIKE_SENTINEL_MS
            && now_ms.saturating_sub(h.last_strike_ms) < dedup_window_ms
        {
            return false;
        }
        let prev_ms = h.last_strike_ms;
        h.last_strike_ms = now_ms;
        if prev_ms == NO_STRIKE_SENTINEL_MS || now_ms.saturating_sub(prev_ms) > strike_decay_idle_ms
        {
            h.timeout_strikes = 1;
        } else {
            h.timeout_strikes = h.timeout_strikes.saturating_add(1);
        }
        self.has_strikes_mirror.store(true, Ordering::Release);
        let healthy = !h.replacing && h.timeout_strikes < SLOT_EVICT_STRIKES;
        self.healthy_mirror.store(healthy, Ordering::Release);
        if h.timeout_strikes >= SLOT_EVICT_STRIKES && !h.replacing && now_ms >= h.retry_after_ms {
            h.replacing = true;
            self.replacing_mirror.store(true, Ordering::Release);
            return true;
        }
        false
    }

    fn record_broken(&self, epoch: u64, now_ms: u64) -> bool {
        let mut h = self.health.lock();
        if h.epoch != epoch {
            return false;
        }
        h.timeout_strikes = h.timeout_strikes.max(SLOT_EVICT_STRIKES);
        self.has_strikes_mirror.store(true, Ordering::Release);
        self.healthy_mirror.store(false, Ordering::Release);
        if !h.replacing && now_ms >= h.retry_after_ms {
            h.replacing = true;
            self.replacing_mirror.store(true, Ordering::Release);
            return true;
        }
        false
    }

    fn try_claim_replace(&self, expected_epoch: u64, now_ms: u64) -> (ReplaceStart, bool) {
        let mut h = self.health.lock();
        if h.epoch > expected_epoch {
            return (ReplaceStart::AlreadyUpgraded, false);
        }
        if h.replacing {
            return (ReplaceStart::InFlight, false);
        }
        if h.timeout_strikes < SLOT_EVICT_STRIKES || now_ms < h.retry_after_ms {
            return (ReplaceStart::BackoffActive, false);
        }
        h.replacing = true;
        self.replacing_mirror.store(true, Ordering::Release);
        self.healthy_mirror.store(false, Ordering::Release);
        (ReplaceStart::InFlight, true)
    }

    fn record_replace_failure(&self, now_ms: u64, guard: &mut ReplaceSlotGuard) {
        {
            let mut h = self.health.lock();
            h.timeout_strikes = h.timeout_strikes.max(SLOT_EVICT_STRIKES);
            h.retry_after_ms = now_ms.saturating_add(SLOT_REPLACE_RETRY_BACKOFF_MS);
            h.replacing = false;
            self.has_strikes_mirror.store(true, Ordering::Release);
            self.replacing_mirror.store(false, Ordering::Release);
            self.healthy_mirror.store(false, Ordering::Release);
            guard.disarm();
        }
        self.replace_notify.notify_waiters();
    }

    fn cancel_healed_timeout_replace(&self, guard: &mut ReplaceSlotGuard) -> bool {
        {
            let mut h = self.health.lock();
            if h.timeout_strikes > 0 {
                return false;
            }
            h.replacing = false;
            self.replacing_mirror.store(false, Ordering::Release);
            self.healthy_mirror.store(true, Ordering::Release);
            guard.disarm();
        }
        self.replace_notify.notify_waiters();
        true
    }

    fn abort_replace(&self) {
        {
            let mut h = self.health.lock();
            h.replacing = false;
            self.replacing_mirror.store(false, Ordering::Release);
            self.healthy_mirror
                .store(h.timeout_strikes < SLOT_EVICT_STRIKES, Ordering::Release);
        }
        self.replace_notify.notify_waiters();
    }
}

struct ReplaceSlotGuard {
    control: Weak<SlotControl>,
    armed: bool,
}

impl ReplaceSlotGuard {
    fn new(control: &Arc<SlotControl>) -> Self {
        Self {
            control: Arc::downgrade(control),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReplaceSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(control) = self.control.upgrade() {
            control.abort_replace();
        }
    }
}

struct SlotInFlightGuard {
    control: Option<Arc<SlotControl>>,
}

impl SlotInFlightGuard {
    fn track(inner: &InnerClient, picked: Option<PickedSlot>) -> Self {
        let control = picked.and_then(|slot_ref| match inner {
            InnerClient::Standalone(standalone) => standalone
                .slots
                .get(slot_ref.idx)
                .map(|slot| Arc::clone(&slot.control)),
            InnerClient::Cluster { .. } => None,
        });
        Self::from_control(control)
    }

    fn from_control(control: Option<Arc<SlotControl>>) -> Self {
        if let Some(ref ctrl) = control {
            ctrl.in_flight.fetch_add(1, Ordering::Relaxed);
        }
        Self { control }
    }
}

impl Drop for SlotInFlightGuard {
    fn drop(&mut self) {
        if let Some(ref ctrl) = self.control {
            let _ = ctrl
                .in_flight
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(1))
                });
        }
    }
}

struct StandaloneSlot {
    /// 持有 `(当前连接, 连接代数)`；读路径克隆，仅在后台新连接握手成功后短暂获取写锁。
    conn: RwLock<(MultiplexedConnection, u64)>,
    /// 冷路径状态机、稳态只读原子镜像与单槽替换唤醒器。
    control: Arc<SlotControl>,
}

struct StandaloneClient {
    client: Arc<redis::Client>,
    pubsub_client: Arc<redis::Client>,
    connection_config: AsyncConnectionConfig,
    slots: Arc<[StandaloneSlot]>,
    next_slot_index: AtomicUsize,
    fallback_slot_index: AtomicUsize,
    created_at: Instant,
    connect_timeout: Duration,
    command_timeout: Duration,
    strike_decay_idle_ms: u64,
    replace_semaphore: Arc<Semaphore>,
}

enum InnerClient {
    Standalone(Box<StandaloneClient>),
    Cluster { connection: ClusterConnection },
}

#[derive(Clone)]
pub struct RedisClient {
    inner: Arc<InnerClient>,
    key_prefix: Arc<str>,
    connect_timeout: Duration,
    command_timeout: Duration,
}

/// Standalone 连接配置：显式绑定连接超时，关闭 `redis 1.8.2` 默认 `500ms` 内层响应超时，
/// 统一由外层 `execute_timed` 执行单次权威计时，消除双定时器竞态与错误类型分裂。
fn standalone_connection_config(connect_timeout: Duration) -> AsyncConnectionConfig {
    AsyncConnectionConfig::new()
        .set_connection_timeout(Some(connect_timeout))
        .set_response_timeout(None)
}

fn compute_dedup_window_ms(command_timeout: Duration) -> u64 {
    crate::num::millis_u64(command_timeout)
        .saturating_mul(3)
        .saturating_div(4)
        .clamp(20, 5_000)
}

fn compute_strike_decay_idle_ms(pool_size: usize, command_timeout: Duration) -> u64 {
    let keepalive_waves = u64::saturating_from(pool_size.div_ceil(KEEPALIVE_CONCURRENCY));
    let single_sweep_ms = keepalive_waves.saturating_mul(crate::num::millis_u64(command_timeout));
    MIN_STRIKE_DECAY_IDLE_MS.max(
        crate::num::millis_u64(KEEPALIVE_INTERVAL)
            .saturating_add(single_sweep_ms)
            .saturating_mul(2),
    )
}

fn build_pool_tcp_settings(command_timeout: Duration) -> TcpSettings {
    let settings = TcpSettings::default().set_nodelay(true);

    #[cfg(not(target_family = "wasm"))]
    let settings = settings.set_keepalive(
        TcpKeepalive::new()
            .with_time(Duration::from_secs(45))
            .with_interval(Duration::from_secs(5))
            .with_retries(3),
    );

    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let settings = {
        let user_timeout = command_timeout.saturating_mul(5).clamp(
            MIN_POOL_TCP_USER_TIMEOUT,
            MAX_POOL_TCP_USER_TIMEOUT.max(command_timeout.saturating_mul(2)),
        );
        settings.set_user_timeout(user_timeout)
    };

    settings
}

fn build_pubsub_tcp_settings() -> TcpSettings {
    let settings = TcpSettings::default().set_nodelay(true);

    #[cfg(not(target_family = "wasm"))]
    let settings = settings.set_keepalive(
        TcpKeepalive::new()
            .with_time(Duration::from_secs(15))
            .with_interval(Duration::from_secs(5))
            .with_retries(3),
    );

    settings
}

fn pick_slot_index<T, F>(
    slots: &[T],
    control_of: F,
    next_slot_index: &AtomicUsize,
    fallback_slot_index: &AtomicUsize,
    exclude_slot: Option<usize>,
) -> Result<(usize, usize)>
where
    F: Fn(&T) -> &SlotControl,
{
    let len = slots.len();
    if len == 0 {
        return Err(RedisError::InvalidInput(
            "redis client has no active connections".to_string(),
        ));
    }
    let ticket = next_slot_index.fetch_add(1, Ordering::Relaxed);
    let start = ticket % len;
    let start_ctrl = control_of(&slots[start]);
    if exclude_slot != Some(start) && start_ctrl.healthy_mirror.load(Ordering::Acquire) {
        if len >= 2 {
            let probe = (start + 1 + (ticket / len) % (len - 1)) % len;
            let probe_ctrl = control_of(&slots[probe]);
            if exclude_slot != Some(probe)
                && probe_ctrl.healthy_mirror.load(Ordering::Acquire)
                && probe_ctrl.in_flight.load(Ordering::Relaxed)
                    < start_ctrl.in_flight.load(Ordering::Relaxed)
            {
                return Ok((start, probe));
            }
        }
        return Ok((start, start));
    }

    let mut candidates = [0usize; MAX_POOL_SIZE];
    let mut count = 0usize;
    for (idx, slot) in slots.iter().enumerate().take(MAX_POOL_SIZE) {
        if exclude_slot != Some(idx) && control_of(slot).healthy_mirror.load(Ordering::Acquire) {
            candidates[count] = idx;
            count += 1;
        }
    }
    if count > 0 {
        let pick = fallback_slot_index.fetch_add(1, Ordering::Relaxed) % count;
        return Ok((start, candidates[pick]));
    }

    let mut fallback_count = 0usize;
    for (idx, slot) in slots.iter().enumerate().take(MAX_POOL_SIZE) {
        if exclude_slot != Some(idx) && !control_of(slot).replacing_mirror.load(Ordering::Acquire) {
            candidates[fallback_count] = idx;
            fallback_count += 1;
        }
    }
    if fallback_count > 0 {
        let pick = fallback_slot_index.fetch_add(1, Ordering::Relaxed) % fallback_count;
        return Ok((start, candidates[pick]));
    }

    if len > 1 {
        let idx = match exclude_slot {
            Some(ex) if ex == start => (start + 1) % len,
            _ => start,
        };
        return Ok((start, idx));
    }

    if exclude_slot == Some(0) {
        return Err(RedisError::InvalidInput(
            "no alternative redis slot available".to_string(),
        ));
    }
    Ok((0, 0))
}

fn redis_metric_op(op: &'static str) -> &'static str {
    match op {
        "GET" | "MGET" | "EXISTS" | "TTL" | "PTTL" | "MEMORY USAGE" | "DBSIZE" | "SCAN" => "get",
        "SET EX" | "SET NX EX" | "DEL" | "PUBLISH" | "GETDEL" => "set",
        "PING" => "ping",
        "MEMORY USAGES" | "EVALSHA PIPELINE" => "pipeline",
        _ => "execute",
    }
}

fn is_noscript_error(error: &redis::RedisError) -> bool {
    error.code() == Some("NOSCRIPT") || error.to_string().to_ascii_uppercase().contains("NOSCRIPT")
}

pub(crate) fn require_redis_url_from_config(config: &RedisConfig) -> anyhow::Result<&str> {
    let url = config.url.trim();
    if url.is_empty() {
        anyhow::bail!("redis.url must not be empty");
    }
    Ok(url)
}

impl RedisClient {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        Self::connect_with_config(&RedisConfig {
            url: url.to_string(),
            ..Default::default()
        })
        .await
    }

    /// 只解析 URL、不打开 TCP 连接。供不访问 Redis 的单元测试构造客户端。
    ///
    /// # Errors
    ///
    /// URL 无法解析时返回错误。
    pub fn unconnected(url: &str) -> anyhow::Result<Self> {
        let connect_timeout = Duration::from_secs(1);
        let command_timeout = Duration::from_secs(1);
        let base_info = url.into_connection_info()?;
        let pool_client = Arc::new(redis::Client::open(
            base_info
                .clone()
                .set_tcp_settings(build_pool_tcp_settings(command_timeout)),
        )?);
        let pubsub_client = Arc::new(redis::Client::open(
            base_info.set_tcp_settings(build_pubsub_tcp_settings()),
        )?);
        Ok(Self {
            inner: Arc::new(InnerClient::Standalone(Box::new(StandaloneClient {
                client: pool_client,
                pubsub_client,
                connection_config: standalone_connection_config(connect_timeout),
                slots: Arc::from(Vec::<StandaloneSlot>::new()),
                next_slot_index: AtomicUsize::new(0),
                fallback_slot_index: AtomicUsize::new(0),
                created_at: Instant::now(),
                connect_timeout,
                command_timeout,
                strike_decay_idle_ms: compute_strike_decay_idle_ms(0, command_timeout),
                replace_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SLOT_REPLACES)),
            }))),
            key_prefix: Arc::from(""),
            connect_timeout,
            command_timeout,
        })
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn connect_with_config(config: &RedisConfig) -> anyhow::Result<Self> {
        let connect_timeout = Duration::from_millis(config.connect_timeout_ms.max(1));
        let command_timeout = Duration::from_millis(config.command_timeout_ms.max(1));
        let url_str = require_redis_url_from_config(config)?;

        let is_cluster =
            url_str.starts_with("redis+cluster://") || url_str.starts_with("rediss+cluster://");

        let inner = if is_cluster {
            let clean_url = url_str
                .replace("redis+cluster://", "redis://")
                .replace("rediss+cluster://", "rediss://");
            let per_attempt_timeout = command_timeout.saturating_add(Duration::from_millis(50));
            let client = ClusterClientBuilder::new(vec![clean_url.as_str()])
                .connection_timeout(connect_timeout)
                .response_timeout(per_attempt_timeout)
                .overall_response_timeout(Some(command_timeout))
                .tcp_settings(build_pool_tcp_settings(command_timeout))
                .build()?;
            let connection = timeout(connect_timeout, client.get_async_connection())
                .await
                .map_err(|_| anyhow::anyhow!("redis cluster connection timed out"))??;
            InnerClient::Cluster { connection }
        } else {
            let base_info = url_str.into_connection_info()?;
            let pool_client = Arc::new(redis::Client::open(
                base_info
                    .clone()
                    .set_tcp_settings(build_pool_tcp_settings(command_timeout)),
            )?);
            let pubsub_client = Arc::new(redis::Client::open(
                base_info.set_tcp_settings(build_pubsub_tcp_settings()),
            )?);
            let connection_config = standalone_connection_config(connect_timeout);
            let pool_size = config.pool_max_size.clamp(1, MAX_POOL_SIZE);
            let mut slots = Vec::with_capacity(pool_size);
            for _ in 0..pool_size {
                let conn = timeout(
                    connect_timeout,
                    pool_client.get_multiplexed_async_connection_with_config(&connection_config),
                )
                .await
                .map_err(|_| anyhow::anyhow!("redis connection timed out"))??;
                slots.push(StandaloneSlot {
                    conn: RwLock::new((conn, 0)),
                    control: Arc::new(SlotControl::new()),
                });
            }
            InnerClient::Standalone(Box::new(StandaloneClient {
                client: pool_client,
                pubsub_client,
                connection_config,
                slots: Arc::from(slots.into_boxed_slice()),
                next_slot_index: AtomicUsize::new(0),
                fallback_slot_index: AtomicUsize::new(0),
                created_at: Instant::now(),
                connect_timeout,
                command_timeout,
                strike_decay_idle_ms: compute_strike_decay_idle_ms(pool_size, command_timeout),
                replace_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SLOT_REPLACES)),
            }))
        };

        let inner = Arc::new(inner);
        Self::spawn_keepalive(&inner, command_timeout);

        Ok(Self {
            inner,
            key_prefix: Arc::from(config.key_prefix.as_str()),
            connect_timeout,
            command_timeout,
        })
    }

    fn spawn_keepalive(inner: &Arc<InnerClient>, command_timeout: Duration) {
        if matches!(&**inner, InnerClient::Standalone(s) if s.slots.is_empty()) {
            return;
        }
        let weak = Arc::downgrade(inner);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(KEEPALIVE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                Self::run_keepalive_sweep(&inner, command_timeout).await;
            }
        });
    }

    async fn run_keepalive_sweep(inner: &Arc<InnerClient>, command_timeout: Duration) {
        match &**inner {
            InnerClient::Standalone(standalone) => {
                let slots = &standalone.slots;
                futures::stream::iter(0..slots.len())
                    .for_each_concurrent(KEEPALIVE_CONCURRENCY, |idx| async move {
                        let slot = &slots[idx];
                        if slot.control.replacing_mirror.load(Ordering::Acquire) {
                            return;
                        }
                        let (mut conn, epoch) = slot.conn.read().clone();
                        let res = Self::execute_timed("PING", command_timeout, async move {
                            let _: String = redis::cmd("PING").query_async(&mut conn).await?;
                            Ok(())
                        })
                        .await;
                        Self::record_slot_outcome(inner, Some(PickedSlot { idx, epoch }), &res);
                    })
                    .await;
            }
            InnerClient::Cluster { connection } => {
                let mut conn = connection.clone();
                let _ = timeout(
                    command_timeout,
                    redis::cmd("PING").query_async::<String>(&mut conn),
                )
                .await;
            }
        }
    }

    #[must_use]
    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    #[must_use]
    pub fn has_active_connections(&self) -> bool {
        match &*self.inner {
            InnerClient::Standalone(standalone) => !standalone.slots.is_empty(),
            InnerClient::Cluster { .. } => true,
        }
    }

    fn pick_connection(
        &self,
        exclude_slot: Option<usize>,
    ) -> Result<(Option<PickedSlot>, InnerConnection)> {
        match &*self.inner {
            InnerClient::Standalone(standalone) => {
                let (start, idx) = pick_slot_index(
                    &standalone.slots,
                    |slot| slot.control.as_ref(),
                    &standalone.next_slot_index,
                    &standalone.fallback_slot_index,
                    exclude_slot,
                )?;
                if idx != start {
                    let skipped = &standalone.slots[start];
                    if !skipped.control.healthy_mirror.load(Ordering::Acquire)
                        && !skipped.control.replacing_mirror.load(Ordering::Acquire)
                    {
                        let _ = Self::try_start_slot_replace(&self.inner, start, u64::MAX);
                    }
                }
                let (conn, epoch) = standalone.slots[idx].conn.read().clone();
                Ok((
                    Some(PickedSlot { idx, epoch }),
                    InnerConnection::Standalone(conn),
                ))
            }
            InnerClient::Cluster { connection } => {
                Ok((None, InnerConnection::Cluster(connection.clone())))
            }
        }
    }

    fn should_retry_connection(error: &redis::RedisError) -> bool {
        if error.is_timeout() {
            return false;
        }
        if error.is_connection_dropped() {
            return true;
        }
        let message = error.to_string().to_lowercase();
        message.contains("connection closed")
            || message.contains("server closed the connection")
            || message.contains("already shutdown")
    }

    fn record_slot_outcome<T>(
        inner: &Arc<InnerClient>,
        picked: Option<PickedSlot>,
        result: &Result<T>,
    ) {
        let Some(slot_ref) = picked else {
            return;
        };
        let InnerClient::Standalone(standalone) = &**inner else {
            return;
        };
        let Some(slot) = standalone.slots.get(slot_ref.idx) else {
            return;
        };
        match result {
            Ok(_) => slot.control.record_success(slot_ref.epoch),
            Err(RedisError::Timeout(_)) => {
                let now_ms = crate::num::millis_u64(standalone.created_at.elapsed());
                let dedup_window_ms = compute_dedup_window_ms(standalone.command_timeout);
                if slot.control.record_timeout(
                    slot_ref.epoch,
                    now_ms,
                    dedup_window_ms,
                    standalone.strike_decay_idle_ms,
                ) {
                    Self::spawn_slot_replace(inner, slot_ref.idx, ReplaceReason::Timeout);
                }
            }
            Err(RedisError::Connection(err)) if err.is_timeout() => {
                let now_ms = crate::num::millis_u64(standalone.created_at.elapsed());
                let dedup_window_ms = compute_dedup_window_ms(standalone.command_timeout);
                if slot.control.record_timeout(
                    slot_ref.epoch,
                    now_ms,
                    dedup_window_ms,
                    standalone.strike_decay_idle_ms,
                ) {
                    Self::spawn_slot_replace(inner, slot_ref.idx, ReplaceReason::Timeout);
                }
            }
            Err(RedisError::Connection(err)) if Self::should_retry_connection(err) => {
                let now_ms = crate::num::millis_u64(standalone.created_at.elapsed());
                if slot.control.record_broken(slot_ref.epoch, now_ms) {
                    Self::spawn_slot_replace(inner, slot_ref.idx, ReplaceReason::Broken);
                }
            }
            Err(_) => {}
        }
    }

    fn try_start_slot_replace(
        inner: &Arc<InnerClient>,
        slot_idx: usize,
        expected_epoch: u64,
    ) -> ReplaceStart {
        let InnerClient::Standalone(standalone) = &**inner else {
            return ReplaceStart::BackoffActive;
        };
        let Some(slot) = standalone.slots.get(slot_idx) else {
            return ReplaceStart::BackoffActive;
        };
        let now_ms = crate::num::millis_u64(standalone.created_at.elapsed());
        let (status, should_spawn) = slot.control.try_claim_replace(expected_epoch, now_ms);
        if should_spawn {
            Self::spawn_slot_replace(inner, slot_idx, ReplaceReason::Broken);
        }
        status
    }

    fn spawn_slot_replace(inner: &Arc<InnerClient>, slot_idx: usize, reason: ReplaceReason) {
        let InnerClient::Standalone(standalone) = &**inner else {
            return;
        };
        let Some(slot) = standalone.slots.get(slot_idx) else {
            return;
        };
        let mut guard = ReplaceSlotGuard::new(&slot.control);
        let weak_inner = Arc::downgrade(inner);
        let client = Arc::clone(&standalone.client);
        let connection_config = standalone.connection_config.clone();
        let created_at = standalone.created_at;
        let connect_timeout = standalone.connect_timeout;
        let replace_semaphore = Arc::clone(&standalone.replace_semaphore);
        tokio::spawn(async move {
            let Ok(_permit) = replace_semaphore.acquire_owned().await else {
                return;
            };
            {
                let Some(inner) = weak_inner.upgrade() else {
                    guard.disarm();
                    return;
                };
                let InnerClient::Standalone(standalone) = &*inner else {
                    guard.disarm();
                    return;
                };
                let Some(slot) = standalone.slots.get(slot_idx) else {
                    guard.disarm();
                    return;
                };
                if reason == ReplaceReason::Timeout
                    && slot.control.cancel_healed_timeout_replace(&mut guard)
                {
                    return;
                }
            }
            let started = Instant::now();
            let connect_res = timeout(
                connect_timeout,
                client.get_multiplexed_async_connection_with_config(&connection_config),
            )
            .await;
            let Some(inner) = weak_inner.upgrade() else {
                guard.disarm();
                return;
            };
            let InnerClient::Standalone(standalone) = &*inner else {
                guard.disarm();
                return;
            };
            let Some(slot) = standalone.slots.get(slot_idx) else {
                guard.disarm();
                return;
            };
            Self::apply_slot_replace_result(
                slot,
                slot_idx,
                started,
                created_at,
                connect_res,
                &mut guard,
            );
        });
    }

    fn apply_slot_replace_result(
        slot: &StandaloneSlot,
        slot_idx: usize,
        started: Instant,
        created_at: Instant,
        connect_res: std::result::Result<
            redis::RedisResult<MultiplexedConnection>,
            tokio::time::error::Elapsed,
        >,
        guard: &mut ReplaceSlotGuard,
    ) {
        match connect_res {
            Ok(Ok(new_conn)) => {
                let (old_conn, new_epoch) = {
                    let mut conn_guard = slot.conn.write();
                    let mut h = slot.control.health.lock();
                    let new_epoch = h.epoch.saturating_add(1);
                    let (old_conn, _) = std::mem::replace(&mut *conn_guard, (new_conn, new_epoch));
                    h.epoch = new_epoch;
                    h.timeout_strikes = 0;
                    h.last_strike_ms = NO_STRIKE_SENTINEL_MS;
                    h.retry_after_ms = 0;
                    h.replacing = false;
                    slot.control
                        .has_strikes_mirror
                        .store(false, Ordering::Release);
                    slot.control
                        .replacing_mirror
                        .store(false, Ordering::Release);
                    slot.control.healthy_mirror.store(true, Ordering::Release);
                    guard.disarm();
                    drop(h);
                    drop(conn_guard);
                    (old_conn, new_epoch)
                };
                drop(old_conn);
                slot.control.replace_notify.notify_waiters();
                crate::metrics::record_redis_slot_replace(true);
                tracing::warn!(
                    slot_idx,
                    new_epoch,
                    elapsed_ms = crate::num::millis_u64(started.elapsed()),
                    "Replaced unhealthy standalone Redis slot connection"
                );
            }
            Ok(Err(error)) => {
                let now_ms = crate::num::millis_u64(created_at.elapsed());
                slot.control.record_replace_failure(now_ms, guard);
                crate::metrics::record_redis_slot_replace(false);
                tracing::warn!(
                    slot_idx,
                    elapsed_ms = crate::num::millis_u64(started.elapsed()),
                    error = %error,
                    "Failed to replace unhealthy standalone Redis slot connection"
                );
            }
            Err(_) => {
                let now_ms = crate::num::millis_u64(created_at.elapsed());
                slot.control.record_replace_failure(now_ms, guard);
                crate::metrics::record_redis_slot_replace(false);
                tracing::warn!(
                    slot_idx,
                    elapsed_ms = crate::num::millis_u64(started.elapsed()),
                    "Timed out replacing unhealthy standalone Redis slot connection"
                );
            }
        }
    }

    async fn acquire_retry_connection(
        &self,
        failed_slot: PickedSlot,
    ) -> Option<(PickedSlot, InnerConnection)> {
        let InnerClient::Standalone(standalone) = &*self.inner else {
            return None;
        };
        if standalone.slots.len() > 1 {
            let (picked_b, conn_b) = self.pick_connection(Some(failed_slot.idx)).ok()?;
            return picked_b.map(|slot_b| (slot_b, conn_b));
        }
        let slot = standalone.slots.first()?;
        let notified = slot.control.replace_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if slot.conn.read().1 == failed_slot.epoch {
            match Self::try_start_slot_replace(&self.inner, 0, failed_slot.epoch) {
                ReplaceStart::InFlight => {
                    let _ = timeout(self.connect_timeout, notified).await;
                }
                ReplaceStart::AlreadyUpgraded => {}
                ReplaceStart::BackoffActive => return None,
            }
        }
        let (new_conn, new_epoch) = slot.conn.read().clone();
        if new_epoch > failed_slot.epoch {
            Some((
                PickedSlot {
                    idx: 0,
                    epoch: new_epoch,
                },
                InnerConnection::Standalone(new_conn),
            ))
        } else {
            None
        }
    }

    #[must_use]
    pub fn nonce_bucket_key(&self, tenant_id: Uuid, bucket_id: i64) -> String {
        nonce_bucket_key(&self.key_prefix, tenant_id, bucket_id)
    }

    #[must_use]
    pub fn cache_key(&self, tenant_id: &str, cache_key_value: &str) -> String {
        crate::redis::keys::cache_key(&self.key_prefix, tenant_id, cache_key_value)
    }

    #[must_use]
    pub fn permission_key(&self, tenant_id: Uuid, product_id: &str) -> String {
        permission_key(&self.key_prefix, tenant_id, product_id)
    }

    /// 按签名时间戳 60s 分桶的原子防重放占坑（`HSETNX` + 首次 `EXPIRE ... NX`）。
    ///
    /// Standalone 模式下仅对确定性连接断开错误执行单次切槽/换代恢复；对 `RedisError::Timeout`
    /// 及底层超时保持绝不重试（防止服务端已执行 `HSETNX` 的超时请求重发后返回 `added == 0`
    /// 触发 `409` 假重放冲突及超时叠加）。
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_nonce_in_bucket_if_absent(
        &self,
        tenant_id: Uuid,
        envelope_timestamp: i64,
        nonce: &str,
        ttl_seconds: i32,
    ) -> Result<bool> {
        const OP: &str = "HSETNX NONCE";
        let bucket_id = envelope_timestamp.div_euclid(NONCE_BUCKET_SECS);
        let key = self.nonce_bucket_key(tenant_id, bucket_id);
        let field = sha256_hex(nonce);
        // 桶生命周期须覆盖最坏 ±clock_skew + 60s 桶宽，确保桶内任意时刻的合法请求不早过期。
        let bucket_ttl = usize::saturating_from(ttl_seconds.max(1))
            .saturating_add(usize::saturating_from(NONCE_BUCKET_SECS));
        let added = self
            .run_idempotent(OP, |mut conn| {
                let key = &key;
                let field = &field;
                async move {
                    NONCE_BUCKET_SCRIPT
                        .key(key)
                        .arg(field)
                        .arg(bucket_ttl)
                        .invoke_async::<i64>(&mut conn)
                        .await
                }
            })
            .await?;
        Ok(added == 1)
    }

    #[must_use]
    pub fn fallback_key(&self, cache_key: &str) -> String {
        fallback_key(&self.key_prefix, cache_key)
    }

    #[must_use]
    pub fn cbpro_snapshot_key(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> String {
        cbpro_snapshot_key(&self.key_prefix, scope_key, product_id, biz_fingerprint)
    }

    #[must_use]
    pub fn cbpro_singleflight_key(
        &self,
        scope_key: &str,
        product_id: &str,
        biz_fingerprint: &str,
    ) -> String {
        cbpro_singleflight_key(&self.key_prefix, scope_key, product_id, biz_fingerprint)
    }

    #[must_use]
    pub fn tenant_idempotency_key(
        &self,
        tenant_id: Uuid,
        product_id: &str,
        method: &str,
        path: &str,
        fingerprint: &str,
    ) -> String {
        tenant_idempotency_key(
            &self.key_prefix,
            tenant_id,
            product_id,
            method,
            path,
            fingerprint,
        )
    }

    #[must_use]
    pub fn billing_balance_key(&self, tenant_id: Uuid) -> String {
        billing_balance_key(&self.key_prefix, tenant_id)
    }

    #[must_use]
    pub fn billing_balance_invalidation_channel(&self) -> String {
        billing_balance_invalidation_channel(&self.key_prefix)
    }

    #[must_use]
    pub fn cache_l1_invalidation_channel(&self) -> String {
        cache_l1_invalidation_channel(&self.key_prefix)
    }

    #[must_use]
    pub fn rate_limit_key(&self, parts: &[&str]) -> String {
        rate_limit_key(&self.key_prefix, parts)
    }

    async fn execute_timed<T, Fut>(
        op: &'static str,
        command_timeout: Duration,
        fut: Fut,
    ) -> Result<T>
    where
        Fut: Future<Output = redis::RedisResult<T>>,
    {
        timeout(command_timeout, fut)
            .await
            .map_err(|_| RedisError::Timeout(op))?
            .map_err(RedisError::from)
    }

    fn record_command_telemetry<T>(op: &'static str, started: Instant, result: &Result<T>) {
        let metric_op = redis_metric_op(op);
        crate::metrics::observe_dep("redis", metric_op, started, result.is_ok());
        let span = crate::trace_spans::CompletedSpan::new(
            format!("redis.{}", op.to_ascii_lowercase().replace(' ', "_")),
            started.elapsed(),
        )
        .client()
        .attr("db.system", "redis")
        .attr("db.operation", op);
        match result {
            Ok(_) => {
                let _ = span.record_under_current();
            }
            Err(error) => {
                let _ = span.error(error.to_string()).record_under_current();
            }
        }
    }

    /// Read-only / naturally idempotent command execution (plus deterministic-disconnect
    /// recovery for `HSETNX NONCE`): retries once only on deterministic connection drop in
    /// Standalone mode after switching to an alternative slot or higher connection epoch.
    /// Never retries on timeout.
    async fn run_idempotent<T, F, Fut>(&self, op: &'static str, mut f: F) -> Result<T>
    where
        F: FnMut(InnerConnection) -> Fut,
        Fut: Future<Output = redis::RedisResult<T>>,
    {
        let started = Instant::now();
        let (picked_a, conn_a) = self.pick_connection(None)?;
        let guard_a = SlotInFlightGuard::track(&self.inner, picked_a);
        let first = Self::execute_timed(op, self.command_timeout, f(conn_a)).await;
        drop(guard_a);
        Self::record_slot_outcome(&self.inner, picked_a, &first);
        let result = match (first, picked_a) {
            (Ok(value), _) => Ok(value),
            (Err(RedisError::Connection(err)), Some(slot_a))
                if Self::should_retry_connection(&err) =>
            {
                if let Some((picked_b, conn_b)) = self.acquire_retry_connection(slot_a).await {
                    let guard_b = SlotInFlightGuard::track(&self.inner, Some(picked_b));
                    let second = Self::execute_timed(op, self.command_timeout, f(conn_b)).await;
                    drop(guard_b);
                    Self::record_slot_outcome(&self.inner, Some(picked_b), &second);
                    second
                } else {
                    Err(RedisError::Connection(err))
                }
            }
            (Err(error), _) => Err(error),
        };
        Self::record_command_telemetry(op, started, &result);
        result
    }

    /// Stateful / non-idempotent command execution (`SET NX EX`, `EVAL`, `PUBLISH`, etc.):
    /// never auto-retries after sending on wire so non-idempotent commands cannot execute twice.
    async fn run_once<T, F, Fut>(&self, op: &'static str, f: F) -> Result<T>
    where
        F: FnOnce(InnerConnection) -> Fut,
        Fut: Future<Output = redis::RedisResult<T>>,
    {
        let started = Instant::now();
        let (picked, conn) = self.pick_connection(None)?;
        let guard = SlotInFlightGuard::track(&self.inner, picked);
        let result = Self::execute_timed(op, self.command_timeout, f(conn)).await;
        drop(guard);
        Self::record_slot_outcome(&self.inner, picked, &result);
        Self::record_command_telemetry(op, started, &result);
        result
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn ping(&self) -> Result<()> {
        self.run_idempotent("PING", |mut conn| async move {
            let _: String = redis::cmd("PING").query_async(&mut conn).await?;
            Ok(())
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.run_idempotent("GET", |mut conn| async move { conn.get(key).await })
            .await
    }

    /// Atomically fetches and deletes `key` (`GETDEL`, Redis >= 6.2) without auto-retry.
    ///
    /// # Errors
    ///
    /// Returns an error if connection acquisition, execution, or timeout fails.
    pub async fn get_del_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.run_once("GETDEL", |mut conn| async move {
            redis::cmd("GETDEL").arg(key).query_async(&mut conn).await
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_ex_bytes(&self, key: &str, value: &[u8], ttl_secs: usize) -> Result<()> {
        let ttl_u64 = ttl_secs as u64;
        self.run_idempotent("SET EX", |mut conn| async move {
            let _: () = conn.set_ex(key, value, ttl_u64).await?;
            Ok(())
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_ex_bytes_multi(&self, items: &[(String, Vec<u8>, usize)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.run_idempotent("SETEX PIPELINE", |mut conn| async move {
            let mut pipe = redis::pipe();
            for (key, value, ttl_secs) in items {
                pipe.cmd("SETEX")
                    .arg(key)
                    .arg(*ttl_secs)
                    .arg(value.as_slice())
                    .ignore();
            }
            let _: () = pipe.query_async(&mut conn).await?;
            Ok(())
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn set_nx_ex(&self, key: &str, value: &[u8], ttl_secs: usize) -> Result<bool> {
        self.run_once("SET NX EX", |mut conn| async move {
            let result: Option<String> = redis::cmd("SET")
                .arg(key)
                .arg(value)
                .arg("NX")
                .arg("EX")
                .arg(ttl_secs)
                .query_async(&mut conn)
                .await?;
            Ok(result.is_some())
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn del(&self, key: &str) -> Result<u64> {
        self.run_idempotent("DEL", |mut conn| async move { conn.del(key).await })
            .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn exists(&self, key: &str) -> Result<bool> {
        self.run_idempotent("EXISTS", |mut conn| async move { conn.exists(key).await })
            .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn mget_bytes(&self, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.run_idempotent("MGET", |mut conn| async move {
            redis::cmd("MGET").arg(keys).query_async(&mut conn).await
        })
        .await
    }

    async fn invoke_script<T>(
        &self,
        script: &redis::Script,
        keys: &[String],
        args: &[String],
    ) -> Result<T>
    where
        T: redis::FromRedisValue,
    {
        self.run_once("EVALSHA", |mut conn| async move {
            let mut inv = script.prepare_invoke();
            for key in keys {
                inv.key(key);
            }
            for arg in args {
                inv.arg(arg);
            }
            inv.invoke_async(&mut conn).await
        })
        .await
    }

    /// Invokes a pre-hashed [`redis::Script`] via `EVALSHA` (auto-loading via `SCRIPT LOAD`
    /// on `NOSCRIPT`) and returns a signed 64-bit integer.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn invoke_script_i64(
        &self,
        script: &redis::Script,
        keys: &[String],
        args: &[String],
    ) -> Result<i64> {
        self.invoke_script(script, keys, args).await
    }

    /// Invokes a pre-hashed [`redis::Script`] via `EVALSHA` and returns an unsigned 64-bit integer.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn invoke_script_u64(
        &self,
        script: &redis::Script,
        keys: &[String],
        args: &[String],
    ) -> Result<u64> {
        self.invoke_script(script, keys, args).await
    }

    /// Invokes a pre-hashed [`redis::Script`] via `EVALSHA` returning either `(i64, u64)` or `None`.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn invoke_script_opt_i64_u64(
        &self,
        script: &redis::Script,
        keys: &[String],
        args: &[String],
    ) -> Result<Option<(i64, u64)>> {
        self.invoke_script(script, keys, args).await
    }

    /// Invokes a pre-hashed [`redis::Script`] via `EVALSHA` and returns a boolean.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn invoke_script_bool(
        &self,
        script: &redis::Script,
        keys: &[String],
        args: &[String],
    ) -> Result<bool> {
        self.invoke_script(script, keys, args).await
    }

    /// Executes a single-key, two-argument (`i64`, `u64`) pre-hashed [`redis::Script`] across
    /// `keys_and_args` using a single Redis Pipeline + `EVALSHA` in Standalone mode (or per-item
    /// `EVALSHA` + `SCRIPT LOAD` via `Script::invoke_async` in Cluster mode).
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn invoke_script_batch_opt_i64_u64(
        &self,
        script: &redis::Script,
        keys_and_args: &[(String, i64, u64)],
    ) -> Result<Vec<Option<(i64, u64)>>> {
        if keys_and_args.is_empty() {
            return Ok(Vec::new());
        }
        let sha1 = script.get_hash();
        self.run_once("EVALSHA PIPELINE", |mut conn| async move {
            match &mut conn {
                InnerConnection::Standalone(standalone) => {
                    let mut pipe = redis::pipe();
                    for (key, arg1, arg2) in keys_and_args {
                        pipe.cmd("EVALSHA")
                            .arg(sha1)
                            .arg(1usize)
                            .arg(key)
                            .arg(*arg1)
                            .arg(*arg2);
                    }
                    match pipe
                        .query_async::<Vec<Option<(i64, u64)>>>(standalone)
                        .await
                    {
                        Ok(values) => Ok(values),
                        Err(err) if is_noscript_error(&err) => {
                            let _: String = script.prepare_invoke().load_async(standalone).await?;
                            pipe.query_async::<Vec<Option<(i64, u64)>>>(standalone)
                                .await
                        }
                        Err(err) => Err(err),
                    }
                }
                InnerConnection::Cluster(cluster) => {
                    let mut out = Vec::with_capacity(keys_and_args.len());
                    for (key, arg1, arg2) in keys_and_args {
                        let val = script
                            .key(key)
                            .arg(*arg1)
                            .arg(*arg2)
                            .invoke_async::<Option<(i64, u64)>>(cluster)
                            .await?;
                        out.push(val);
                    }
                    Ok(out)
                }
            }
        })
        .await
    }

    /// Publishes a UTF-8 message to a Redis Pub/Sub channel.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn publish(&self, channel: &str, payload: &str) -> Result<u64> {
        self.run_once("PUBLISH", |mut conn| async move {
            redis::cmd("PUBLISH")
                .arg(channel)
                .arg(payload)
                .query_async(&mut conn)
                .await
        })
        .await
    }

    /// Spawns a resilient background Redis Pub/Sub listener for `channel`.
    /// For unconnected test clients (`slots.is_empty()`), returns immediately without connecting.
    pub fn spawn_pubsub_listener<F>(
        &self,
        channel: String,
        label: &'static str,
        on_message: F,
    ) -> Option<tokio::task::JoinHandle<()>>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let client = match &*self.inner {
            InnerClient::Standalone(standalone) => {
                if standalone.slots.is_empty() {
                    return None;
                }
                Arc::clone(&standalone.pubsub_client)
            }
            InnerClient::Cluster { .. } => {
                tracing::info!(
                    label,
                    channel = %channel,
                    "Redis cluster mode active; relying on short L1 TTL without standalone pubsub"
                );
                return None;
            }
        };
        let connect_timeout = self.connect_timeout;
        let command_timeout = self.command_timeout;
        Some(tokio::spawn(async move {
            let mut backoff_secs = 1u64;
            loop {
                let pubsub_res = timeout(connect_timeout, client.get_async_pubsub()).await;
                let mut pubsub = match pubsub_res {
                    Ok(Ok(ps)) => ps,
                    Ok(Err(error)) => {
                        tracing::warn!(
                            label,
                            channel = %channel,
                            error = %error,
                            "Redis pubsub connect failed; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                    Err(_) => {
                        tracing::warn!(
                            label,
                            channel = %channel,
                            "Redis pubsub connect timed out; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                };
                match timeout(command_timeout, pubsub.subscribe(&channel)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(
                            label,
                            channel = %channel,
                            error = %error,
                            "Redis pubsub subscribe failed; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                    Err(_) => {
                        tracing::warn!(
                            label,
                            channel = %channel,
                            "Redis pubsub subscribe timed out; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                }
                tracing::info!(label, channel = %channel, "Subscribed to Redis invalidation channel");
                backoff_secs = 1;
                let mut stream = pubsub.on_message();
                while let Some(msg) = stream.next().await {
                    if let Ok(payload) = msg.get_payload::<String>() {
                        on_message(payload);
                    }
                }
                tracing::warn!(label, channel = %channel, "Redis pubsub stream ended; reconnecting");
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            }
        }))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn ttl(&self, key: &str) -> Result<i64> {
        self.run_idempotent("TTL", |mut conn| async move { conn.ttl(key).await })
            .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn pttl(&self, key: &str) -> Result<i64> {
        self.run_idempotent("PTTL", |mut conn| async move { conn.pttl(key).await })
            .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn scan_match(&self, pattern: &str) -> Result<Vec<String>> {
        self.run_idempotent("SCAN", |mut conn| async move {
            let mut cursor: u64 = 0;
            let mut keys = Vec::new();
            loop {
                let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                    .arg(cursor)
                    .arg("MATCH")
                    .arg(pattern)
                    .arg("COUNT")
                    .arg(1000)
                    .query_async(&mut conn)
                    .await?;
                keys.extend(batch);
                if next_cursor == 0 {
                    break;
                }
                cursor = next_cursor;
            }
            Ok(keys)
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn memory_usage(&self, key: &str) -> Result<u64> {
        self.run_idempotent("MEMORY USAGE", |mut conn| async move {
            redis::cmd("MEMORY")
                .arg("USAGE")
                .arg(key)
                .query_async(&mut conn)
                .await
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn dbsize(&self) -> Result<u64> {
        self.run_idempotent("DBSIZE", |mut conn| async move {
            redis::cmd("DBSIZE").query_async(&mut conn).await
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn del_multiple(&self, keys: &[String]) -> Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        self.run_idempotent("DEL", |mut conn| async move {
            redis::cmd("DEL").arg(keys).query_async(&mut conn).await
        })
        .await
    }

    /// Non-blocking bulk delete via Redis `UNLINK`.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn unlink_multiple(&self, keys: &[String]) -> Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        self.run_idempotent("UNLINK", |mut conn| async move {
            redis::cmd("UNLINK").arg(keys).query_async(&mut conn).await
        })
        .await
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn memory_usages(&self, keys: &[String]) -> Result<Vec<Option<u64>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.run_idempotent("MEMORY USAGES", |mut conn| async move {
            let mut pipe = redis::pipe();
            for key in keys {
                pipe.cmd("MEMORY").arg("USAGE").arg(key);
            }
            pipe.query_async(&mut conn).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InnerClient, MAX_CONCURRENT_SLOT_REPLACES, MAX_POOL_SIZE, MIN_STRIKE_DECAY_IDLE_MS,
        NO_STRIKE_SENTINEL_MS, RedisClient, ReplaceReason, ReplaceSlotGuard, ReplaceStart,
        SLOT_EVICT_STRIKES, SLOT_REPLACE_RETRY_BACKOFF_MS, SlotControl, SlotInFlightGuard,
        build_pool_tcp_settings, build_pubsub_tcp_settings, compute_dedup_window_ms,
        compute_strike_decay_idle_ms, pick_slot_index, require_redis_url_from_config,
        standalone_connection_config,
    };
    use crate::redis::config::RedisConfig;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;
    use uuid::Uuid;

    #[test]
    fn standalone_connection_config_sets_connect_timeout_and_disables_inner_response_timeout() {
        let config = standalone_connection_config(Duration::from_millis(1500));
        let dbg = format!("{config:?}");
        assert!(
            dbg.contains("connection_timeout: Some(1.5s)"),
            "unexpected AsyncConnectionConfig debug: {dbg}"
        );
        assert!(
            dbg.contains("response_timeout: None"),
            "unexpected AsyncConnectionConfig debug: {dbg}"
        );
    }

    #[test]
    fn tcp_settings_enforce_nodelay_pool_user_timeout_and_pubsub_keepalive() {
        let pool_short = build_pool_tcp_settings(Duration::from_millis(200));
        let pool_mid = build_pool_tcp_settings(Duration::from_millis(500));
        let pool_one_sec = build_pool_tcp_settings(Duration::from_millis(1_000));
        let pool_slow = build_pool_tcp_settings(Duration::from_millis(3_000));
        let pubsub = build_pubsub_tcp_settings();

        assert!(pool_short.nodelay());
        assert!(pool_mid.nodelay());
        assert!(pool_one_sec.nodelay());
        assert!(pool_slow.nodelay());
        assert!(pubsub.nodelay());

        #[cfg(not(target_family = "wasm"))]
        {
            let pool_ka = format!("{:?}", pool_short.keepalive());
            assert!(pool_ka.contains("45s"), "pool keepalive={pool_ka}");
            assert!(pool_ka.contains("5s"), "pool keepalive={pool_ka}");
            assert!(
                pool_ka.contains("retries: Some(3)"),
                "pool keepalive={pool_ka}"
            );

            let pubsub_ka = format!("{:?}", pubsub.keepalive());
            assert!(pubsub_ka.contains("15s"), "pubsub keepalive={pubsub_ka}");
            assert!(pubsub_ka.contains("5s"), "pubsub keepalive={pubsub_ka}");
            assert!(
                pubsub_ka.contains("retries: Some(3)"),
                "pubsub keepalive={pubsub_ka}"
            );
        }

        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        {
            assert_eq!(
                pool_short.user_timeout(),
                Some(Duration::from_millis(1_500))
            );
            assert_eq!(pool_mid.user_timeout(), Some(Duration::from_millis(2_000)));
            assert_eq!(
                pool_one_sec.user_timeout(),
                Some(Duration::from_millis(2_000))
            );
            assert_eq!(pool_slow.user_timeout(), Some(Duration::from_millis(6_000)));
            assert!(pubsub.user_timeout().is_none());
        }
    }

    #[test]
    fn slot_health_deduplicates_window_decays_idle_and_ignores_stale_epoch() {
        let control = SlotControl::new();
        let dedup_ms = compute_dedup_window_ms(Duration::from_millis(300));
        assert_eq!(dedup_ms, 225);
        let default_decay_ms = compute_strike_decay_idle_ms(64, Duration::from_millis(300));
        assert_eq!(default_decay_ms, MIN_STRIKE_DECAY_IDLE_MS);
        let long_decay_ms = compute_strike_decay_idle_ms(64, Duration::from_millis(5_000));
        assert_eq!(long_decay_ms, 140_000);

        // 1) Same-window timeouts fold into a single strike.
        assert!(!control.record_timeout(0, 1_000, dedup_ms, default_decay_ms));
        assert!(!control.record_timeout(0, 1_100, dedup_ms, default_decay_ms));
        assert!(!control.record_timeout(0, 1_224, dedup_ms, default_decay_ms));
        {
            let h = control.health.lock();
            assert_eq!(h.timeout_strikes, 1);
            assert!(!h.replacing);
        }
        assert!(control.healthy_mirror.load(Ordering::Acquire));
        assert!(control.has_strikes_mirror.load(Ordering::Acquire));

        // 2) Idle beyond decay resets strike count back to 1 instead of evicting.
        let after_idle = 1_000 + default_decay_ms + 1;
        assert!(!control.record_timeout(0, after_idle, dedup_ms, default_decay_ms));
        {
            let h = control.health.lock();
            assert_eq!(h.timeout_strikes, 1);
        }

        // 3) Cross-window second timeout evicts and atomically claims replacement.
        let second_win = after_idle + dedup_ms;
        assert!(control.record_timeout(0, second_win, dedup_ms, default_decay_ms));
        assert!(!control.healthy_mirror.load(Ordering::Acquire));
        assert!(control.replacing_mirror.load(Ordering::Acquire));
        // Already replacing -> does not spawn a second replacement.
        assert!(!control.record_timeout(0, second_win + dedup_ms, dedup_ms, default_decay_ms));

        // 4) Advance to epoch 1; stale epoch 0 outcomes must be completely ignored.
        {
            let mut h = control.health.lock();
            h.epoch = 1;
            h.timeout_strikes = 0;
            h.last_strike_ms = NO_STRIKE_SENTINEL_MS;
            h.replacing = false;
            control.has_strikes_mirror.store(false, Ordering::Release);
            control.replacing_mirror.store(false, Ordering::Release);
            control.healthy_mirror.store(true, Ordering::Release);
        }
        assert!(!control.record_timeout(0, second_win + 1_000, dedup_ms, default_decay_ms));
        assert!(!control.record_broken(0, second_win + 1_000));
        assert!(control.healthy_mirror.load(Ordering::Acquire));
        assert!(!control.has_strikes_mirror.load(Ordering::Acquire));

        // 5) Same-epoch Ok(_) clears strikes and restores mirrors.
        assert!(!control.record_timeout(1, second_win + 2_000, dedup_ms, default_decay_ms));
        assert!(control.has_strikes_mirror.load(Ordering::Acquire));
        control.record_success(0);
        assert!(control.has_strikes_mirror.load(Ordering::Acquire));
        control.record_success(1);
        {
            let h = control.health.lock();
            assert_eq!(h.timeout_strikes, 0);
            assert_eq!(h.last_strike_ms, NO_STRIKE_SENTINEL_MS);
        }
        assert!(!control.has_strikes_mirror.load(Ordering::Acquire));
        assert!(control.healthy_mirror.load(Ordering::Acquire));
    }

    #[test]
    fn degraded_slot_selection_spreads_evenly_without_bursts() {
        // Case A: 64 slots, 62 bad & 2 healthy (indices 7 and 41).
        let controls: Vec<SlotControl> = (0..64)
            .map(|idx| {
                let c = SlotControl::new();
                if idx != 7 && idx != 41 {
                    c.healthy_mirror.store(false, Ordering::Release);
                }
                c
            })
            .collect();
        let next = AtomicUsize::new(0);
        let fallback = AtomicUsize::new(0);
        let mut counts = [0usize; 64];
        let mut prev_pick: Option<usize> = None;
        for _ in 0..128 {
            let (_, idx) = pick_slot_index(&controls, |c| c, &next, &fallback, None).expect("pick");
            assert!(idx == 7 || idx == 41, "unexpected unhealthy slot {idx}");
            counts[idx] += 1;
            if let Some(prev) = prev_pick {
                // Only at the 2 ticks where `start` itself lands on 7 or 41 can the fast-path
                // repeat once; never a multi-request burst on a single healthy slot.
                assert!(
                    counts[7].abs_diff(counts[41]) <= 2,
                    "uneven spread: 7={} 41={} prev={prev}",
                    counts[7],
                    counts[41]
                );
            }
            prev_pick = Some(idx);
        }
        assert_eq!(counts[7], 64);
        assert_eq!(counts[41], 64);

        // Exclude one healthy slot -> must always route to the other healthy slot.
        for _ in 0..32 {
            let (_, idx) =
                pick_slot_index(&controls, |c| c, &next, &fallback, Some(7)).expect("pick");
            assert_eq!(idx, 41);
        }

        // Case B: 64 slots with periodic even slots healthy (gcd(64, 32) = 32).
        let even_controls: Vec<SlotControl> = (0..64)
            .map(|idx| {
                let c = SlotControl::new();
                if idx % 2 != 0 {
                    c.healthy_mirror.store(false, Ordering::Release);
                }
                c
            })
            .collect();
        let even_next = AtomicUsize::new(0);
        let even_fallback = AtomicUsize::new(0);
        let mut even_counts = [0usize; 64];
        for _ in 0..128 {
            let (_, idx) = pick_slot_index(&even_controls, |c| c, &even_next, &even_fallback, None)
                .expect("pick");
            assert_eq!(idx % 2, 0);
            even_counts[idx] += 1;
        }
        for (idx, count) in even_counts.iter().enumerate() {
            if idx % 2 == 0 {
                assert_eq!(*count, 4, "even slot {idx} got skewed count {count}");
            } else {
                assert_eq!(*count, 0);
            }
        }

        // Case C: oversized slice (> MAX_POOL_SIZE) stays bounded and excludes requested slot.
        let oversized: Vec<SlotControl> = (0..(MAX_POOL_SIZE + 4))
            .map(|_| {
                let c = SlotControl::new();
                c.healthy_mirror.store(false, Ordering::Release);
                c.replacing_mirror.store(true, Ordering::Release);
                c
            })
            .collect();
        let over_next = AtomicUsize::new(0);
        let over_fb = AtomicUsize::new(0);
        let (_, picked) = pick_slot_index(&oversized, |c| c, &over_next, &over_fb, Some(0))
            .expect("fallback pick");
        assert_ne!(picked, 0);
    }

    #[test]
    fn p2c_slot_selection_bypasses_congested_slot_respects_exclude_and_degrades_to_rr() {
        let controls: Vec<SlotControl> = (0..4).map(|_| SlotControl::new()).collect();
        let next = AtomicUsize::new(0);
        let fallback = AtomicUsize::new(0);

        // Equal in_flight across all healthy candidates degrades strictly to round-robin.
        for ctrl in &controls {
            ctrl.in_flight.store(3, Ordering::Relaxed);
        }
        let rr_picks: Vec<usize> = (0..8)
            .map(|_| {
                pick_slot_index(&controls, |c| c, &next, &fallback, None)
                    .expect("pick")
                    .1
            })
            .collect();
        assert_eq!(rr_picks, vec![0, 1, 2, 3, 0, 1, 2, 3]);

        // Single congested slot (slot 0) is bypassed via P2C in favor of lighter probe slot.
        for ctrl in &controls {
            ctrl.in_flight.store(0, Ordering::Relaxed);
        }
        controls[0].in_flight.store(5, Ordering::Relaxed);
        let next = AtomicUsize::new(0);
        // ticket=0 -> start=0, probe=(0 + 1 + 0) % 4 = 1 (in_flight 0 < 5) -> picks 1.
        assert_eq!(
            pick_slot_index(&controls, |c| c, &next, &fallback, None).expect("pick"),
            (0, 1)
        );

        // If probe slot is excluded, P2C must not pick the excluded slot and stays on healthy start.
        let next = AtomicUsize::new(0);
        assert_eq!(
            pick_slot_index(&controls, |c| c, &next, &fallback, Some(1)).expect("pick"),
            (0, 0)
        );

        // If probe slot is unhealthy, P2C stays on healthy start.
        controls[1].healthy_mirror.store(false, Ordering::Release);
        let next = AtomicUsize::new(0);
        assert_eq!(
            pick_slot_index(&controls, |c| c, &next, &fallback, None).expect("pick"),
            (0, 0)
        );
        controls[1].healthy_mirror.store(true, Ordering::Release);

        // If start itself is excluded, falls back to healthy scan and never returns start.
        let next = AtomicUsize::new(0);
        let (start, idx) =
            pick_slot_index(&controls, |c| c, &next, &fallback, Some(0)).expect("pick");
        assert_eq!(start, 0);
        assert_ne!(idx, 0);

        // SlotInFlightGuard increments on track, decrements on drop, and saturates at 0.
        let ctrl = Arc::new(SlotControl::new());
        {
            let _g1 = SlotInFlightGuard::from_control(Some(Arc::clone(&ctrl)));
            let _g2 = SlotInFlightGuard::from_control(Some(Arc::clone(&ctrl)));
            assert_eq!(ctrl.in_flight.load(Ordering::Relaxed), 2);
            // Force counter to 0 before drop to verify saturating_sub does not underflow.
            ctrl.in_flight.store(0, Ordering::Relaxed);
        }
        assert_eq!(ctrl.in_flight.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn single_slot_replace_guard_and_backoff_transitions() {
        let control = Arc::new(SlotControl::new());

        // Healthy slot (< SLOT_EVICT_STRIKES) does not start replace.
        assert_eq!(
            control.try_claim_replace(0, 1_000),
            (ReplaceStart::BackoffActive, false)
        );

        // Broken slot claims replace and fails -> enters backoff window.
        assert!(control.record_broken(0, 1_000));
        let mut guard = ReplaceSlotGuard::new(&control);
        assert_eq!(
            control.try_claim_replace(0, 1_050),
            (ReplaceStart::InFlight, false)
        );
        control.record_replace_failure(1_100, &mut guard);
        drop(guard);

        // Inside 300ms backoff -> BackoffActive.
        assert_eq!(
            control.try_claim_replace(0, 1_100 + SLOT_REPLACE_RETRY_BACKOFF_MS - 1),
            (ReplaceStart::BackoffActive, false)
        );
        // After backoff -> claims InFlight + should_spawn=true.
        assert_eq!(
            control.try_claim_replace(0, 1_100 + SLOT_REPLACE_RETRY_BACKOFF_MS),
            (ReplaceStart::InFlight, true)
        );

        // Dropping armed guard resets replacing while preserving unhealthy mirror invariant.
        let notified = control.replace_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let _armed = ReplaceSlotGuard::new(&control);
        }
        notified.await;
        assert!(!control.replacing_mirror.load(Ordering::Acquire));
        assert!(!control.healthy_mirror.load(Ordering::Acquire));

        // If strikes recovered below threshold before abnormal drop, healthy_mirror becomes true.
        {
            let mut h = control.health.lock();
            h.timeout_strikes = 0;
            h.replacing = true;
            control.replacing_mirror.store(true, Ordering::Release);
            control.healthy_mirror.store(false, Ordering::Release);
        }
        {
            let _armed = ReplaceSlotGuard::new(&control);
        }
        assert!(!control.replacing_mirror.load(Ordering::Acquire));
        assert!(control.healthy_mirror.load(Ordering::Acquire));

        // Upgraded epoch returns AlreadyUpgraded.
        {
            let mut h = control.health.lock();
            h.epoch = 2;
        }
        assert_eq!(
            control.try_claim_replace(0, 5_000),
            (ReplaceStart::AlreadyUpgraded, false)
        );
    }

    #[test]
    fn require_redis_url_rejects_empty_and_accepts_non_empty() {
        assert!(require_redis_url_from_config(&RedisConfig::default()).is_err());
        let cfg = RedisConfig {
            url: "redis://:p%40ss%3Aw%2Frd%3F%231%25@redis.internal:6379/2".to_string(),
            ..RedisConfig::default()
        };
        let url = require_redis_url_from_config(&cfg).expect("url");
        redis::Client::open(url).expect("redis::Client::open must accept encoded password");
    }

    #[tokio::test]
    async fn unconnected_client_returns_error_instead_of_panicking_on_empty_pool() {
        let client = RedisClient::unconnected("redis://127.0.0.1:6379").expect("unconnected");
        assert!(!client.has_active_connections());
        let err = client.get_bytes("k").await.expect_err("must return Err");
        assert!(err.to_string().contains("no active connections"));
        let err_nx = client
            .set_nx_ex("k", b"1", 10)
            .await
            .expect_err("must return Err");
        assert!(err_nx.to_string().contains("no active connections"));
    }

    async fn read_resp_command<R>(reader: &mut R) -> Option<Vec<String>>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};

        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await.ok()?;
            let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            reader.read_exact(&mut buf).await.ok()?;
            items.push(String::from_utf8_lossy(&buf[..len]).into_owned());
        }
        Some(items)
    }

    fn slot_snapshot(client: &RedisClient, idx: usize) -> (u64, u32, bool, bool) {
        let InnerClient::Standalone(standalone) = &*client.inner else {
            panic!("expected standalone client");
        };
        let slot = &standalone.slots[idx];
        let h = slot.control.health.lock();
        (
            h.epoch,
            h.timeout_strikes,
            slot.control.healthy_mirror.load(Ordering::Acquire),
            slot.control.replacing_mirror.load(Ordering::Acquire),
        )
    }

    #[tokio::test]
    async fn nonce_hsetnx_reconnects_once_on_broken_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let eval_attempts = Arc::new(AtomicUsize::new(0));
        let eval_attempts_srv = Arc::clone(&eval_attempts);
        tokio::spawn(async move {
            for conn_idx in 0usize..4 {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let attempts = Arc::clone(&eval_attempts_srv);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("EVALSHA") || cmd.eq_ignore_ascii_case("EVAL") {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            if conn_idx == 0 {
                                return;
                            }
                            let _ = wr.write_all(b":1\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            let _ = wr.write_all(b"+PONG\r\n").await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}"),
            pool_max_size: 1,
            connect_timeout_ms: 500,
            command_timeout_ms: 300,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");
        let inserted = client
            .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "nonce-ok", 300)
            .await
            .expect("broken socket must recover via single slot replacement");
        assert!(inserted);
        assert_eq!(eval_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn nonce_hsetnx_never_retries_on_timeout() {
        let stall_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let stall_attempts = Arc::new(AtomicUsize::new(0));
        let stall_attempts_srv = Arc::clone(&stall_attempts);
        tokio::spawn(async move {
            while let Ok((sock, _)) = stall_listener.accept().await {
                let attempts = Arc::clone(&stall_attempts_srv);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("EVALSHA") || cmd.eq_ignore_ascii_case("EVAL") {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(400)).await;
                            return;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            let _ = wr.write_all(b"+PONG\r\n").await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let stall_cfg = RedisConfig {
            url: format!("redis://{stall_addr}"),
            pool_max_size: 1,
            connect_timeout_ms: 500,
            command_timeout_ms: 80,
            ..RedisConfig::default()
        };
        let stall_client = RedisClient::connect_with_config(&stall_cfg)
            .await
            .expect("connect stall redis");
        let err = stall_client
            .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "nonce-stall", 300)
            .await
            .expect_err("stalled command must fail closed on timeout");
        assert_eq!(
            stall_attempts.load(Ordering::SeqCst),
            1,
            "timeout must never retry nonce HSETNX, err={err}"
        );
    }

    async fn spawn_blackhole_mock_server() -> (
        std::net::SocketAddr,
        Arc<[AtomicUsize; 3]>,
        Arc<Notify>,
        Arc<Notify>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn_hits = Arc::new([
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        ]);
        let replace_started = Arc::new(Notify::new());
        let replace_gate = Arc::new(Notify::new());
        let srv_hits = Arc::clone(&conn_hits);
        let srv_started = Arc::clone(&replace_started);
        let srv_gate = Arc::clone(&replace_gate);
        tokio::spawn(async move {
            for conn_idx in 0usize..3 {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&srv_hits);
                let started = Arc::clone(&srv_started);
                let gate = Arc::clone(&srv_gate);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("SELECT") {
                            if conn_idx == 2 {
                                started.notify_one();
                                gate.notified().await;
                            }
                            let _ = wr.write_all(b"+OK\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("EVALSHA")
                            || cmd.eq_ignore_ascii_case("EVAL")
                        {
                            hits[conn_idx].fetch_add(1, Ordering::SeqCst);
                            if conn_idx == 0 {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                return;
                            }
                            let _ = wr.write_all(b":1\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });
        (addr, conn_hits, replace_started, replace_gate)
    }

    #[tokio::test]
    async fn standalone_blackhole_slot_is_evicted_and_replaced() {
        let (addr, conn_hits, replace_started, replace_gate) = spawn_blackhole_mock_server().await;
        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 2,
            connect_timeout_ms: 500,
            command_timeout_ms: 80,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        // Strike 1 on slot 0 (timeout), slot 1 succeeds.
        assert!(
            client
                .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "n1", 300)
                .await
                .is_err()
        );
        assert!(
            client
                .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "n2", 300)
                .await
                .expect("slot 1 ok")
        );
        // Wait past dedup window (60ms for 80ms command_timeout) and strike 2 on slot 0.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            client
                .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "n3", 300)
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(2), replace_started.notified())
            .await
            .expect("replacement handshake must start");

        // While slot 0 replacement is gated, 20 consecutive calls must route 100% to conn 1.
        let before_c0 = conn_hits[0].load(Ordering::SeqCst);
        let before_c1 = conn_hits[1].load(Ordering::SeqCst);
        for i in 0..20 {
            let ok = client
                .set_nonce_in_bucket_if_absent(
                    Uuid::now_v7(),
                    1_767_225_600,
                    &format!("gated-{i}"),
                    300,
                )
                .await
                .expect("must route to healthy slot 1");
            assert!(ok);
        }
        assert_eq!(conn_hits[0].load(Ordering::SeqCst), before_c0);
        assert_eq!(conn_hits[1].load(Ordering::SeqCst), before_c1 + 20);

        // Release gate -> replacement finishes and slot 0 epoch increments to 1.
        replace_gate.notify_waiters();
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot_snapshot(&client, 0).0 < 1 {
            assert!(Instant::now() < deadline, "slot 0 did not upgrade");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(slot_snapshot(&client, 0), (1, 0, true, false));

        for i in 0..10 {
            assert!(
                client
                    .set_nonce_in_bucket_if_absent(
                        Uuid::now_v7(),
                        1_767_225_600,
                        &format!("after-{i}"),
                        300,
                    )
                    .await
                    .expect("both slots healthy")
            );
        }
        assert!(conn_hits[2].load(Ordering::SeqCst) >= 4);
    }

    #[tokio::test]
    async fn concurrent_inflight_timeouts_deduplicated_per_window() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let srv_accepted = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                srv_accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("GET") {
                            tokio::time::sleep(Duration::from_millis(400)).await;
                            let _ = wr.write_all(b"$-1\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 1,
            connect_timeout_ms: 500,
            command_timeout_ms: 120,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        let mut handles = Vec::with_capacity(20);
        for i in 0..20 {
            let c = client.clone();
            handles.push(tokio::spawn(
                async move { c.get_bytes(&format!("k-{i}")).await },
            ));
        }
        for handle in handles {
            assert!(handle.await.unwrap().is_err());
        }

        let (epoch, strikes, healthy, replacing) = slot_snapshot(&client, 0);
        assert_eq!(epoch, 0);
        assert_eq!(strikes, 1, "same-window timeouts must fold into 1 strike");
        assert!(strikes < SLOT_EVICT_STRIKES);
        assert!(healthy);
        assert!(!replacing);
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "single-window timeout burst must not trigger replacement"
        );
    }

    #[tokio::test]
    async fn broken_socket_retries_via_healthy_slot_without_pool_bypass() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let conn0_evals = Arc::new(AtomicUsize::new(0));
        let srv_accepted = Arc::clone(&accepted);
        let srv_conn0 = Arc::clone(&conn0_evals);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = srv_accepted.fetch_add(1, Ordering::SeqCst);
                let c0 = Arc::clone(&srv_conn0);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("EVALSHA") || cmd.eq_ignore_ascii_case("EVAL") {
                            if conn_idx == 0 {
                                c0.fetch_add(1, Ordering::SeqCst);
                                return;
                            }
                            let _ = wr.write_all(b":1\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 2,
            connect_timeout_ms: 500,
            command_timeout_ms: 300,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        let mut handles = Vec::with_capacity(12);
        for i in 0..12 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                c.set_nonce_in_bucket_if_absent(
                    Uuid::now_v7(),
                    1_767_225_600,
                    &format!("retry-{i}"),
                    300,
                )
                .await
            }));
        }
        for handle in handles {
            assert!(
                handle
                    .await
                    .unwrap()
                    .expect("must succeed via healthy slot")
            );
        }
        // Wait briefly for any singleflight background replace to settle.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(conn0_evals.load(Ordering::SeqCst) >= 1);
        assert!(
            accepted.load(Ordering::SeqCst) <= 3,
            "expected at most 2 initial + 1 singleflight replace, got {}",
            accepted.load(Ordering::SeqCst)
        );
    }

    async fn spawn_single_slot_mock(
        fail_reconnect: bool,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let srv_accepted = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = srv_accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("SELECT") {
                            if conn_idx >= 1 {
                                if fail_reconnect {
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(30)).await;
                            }
                            let _ = wr.write_all(b"+OK\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("EVALSHA")
                            || cmd.eq_ignore_ascii_case("EVAL")
                        {
                            if conn_idx == 0 {
                                if !fail_reconnect {
                                    tokio::time::sleep(Duration::from_millis(15)).await;
                                }
                                return;
                            }
                            let _ = wr.write_all(b":1\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });
        (addr, accepted)
    }

    #[tokio::test]
    async fn single_slot_concurrent_broken_sockets_share_singleflight_replace() {
        // Part A: 20 concurrent broken-socket requests share 1 singleflight reconnect.
        let (addr, accepted) = spawn_single_slot_mock(false).await;
        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 1,
            connect_timeout_ms: 500,
            command_timeout_ms: 300,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");
        let mut handles = Vec::with_capacity(20);
        for i in 0..20 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                c.set_nonce_in_bucket_if_absent(
                    Uuid::now_v7(),
                    1_767_225_600,
                    &format!("sf-{i}"),
                    300,
                )
                .await
            }));
        }
        for handle in handles {
            assert!(handle.await.unwrap().expect("shared singleflight retry ok"));
        }
        assert_eq!(slot_snapshot(&client, 0).0, 1);
        assert_eq!(accepted.load(Ordering::SeqCst), 2);

        // Part B: failed replacement enters backoff; subsequent broken calls fail fast.
        let (fail_addr, fail_accepted) = spawn_single_slot_mock(true).await;
        let fail_cfg = RedisConfig {
            url: format!("redis://{fail_addr}/1"),
            pool_max_size: 1,
            connect_timeout_ms: 600,
            command_timeout_ms: 300,
            ..RedisConfig::default()
        };
        let fail_client = RedisClient::connect_with_config(&fail_cfg)
            .await
            .expect("connect fail mock");
        assert!(
            fail_client
                .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "bo-1", 300)
                .await
                .is_err()
        );
        assert_eq!(fail_accepted.load(Ordering::SeqCst), 2);
        assert_eq!(slot_snapshot(&fail_client, 0).0, 0);

        let started = Instant::now();
        assert!(
            fail_client
                .set_nonce_in_bucket_if_absent(Uuid::now_v7(), 1_767_225_600, "bo-2", 300)
                .await
                .is_err()
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "backoff call must fail fast without waiting connect_timeout"
        );
        assert_eq!(
            fail_accepted.load(Ordering::SeqCst),
            2,
            "backoff must prevent reconnect storm"
        );
    }

    #[tokio::test]
    async fn all_slots_unhealthy_falls_back_to_probe_and_recovers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stalled = Arc::new(AtomicBool::new(true));
        let accepted = Arc::new(AtomicUsize::new(0));
        let srv_stalled = Arc::clone(&stalled);
        let srv_accepted = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = srv_accepted.fetch_add(1, Ordering::SeqCst);
                let is_stalled = Arc::clone(&srv_stalled);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("SELECT") {
                            if conn_idx >= 2 && is_stalled.load(Ordering::Acquire) {
                                return;
                            }
                            let _ = wr.write_all(b"+OK\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("GET") {
                            if is_stalled.load(Ordering::Acquire) {
                                tokio::time::sleep(Duration::from_millis(140)).await;
                            }
                            let _ = wr.write_all(b"$2\r\nok\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 2,
            connect_timeout_ms: 500,
            command_timeout_ms: 80,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        // Trigger 2 cross-window timeouts on both slots so both become unhealthy.
        assert!(client.get_bytes("p1").await.is_err());
        assert!(client.get_bytes("p2").await.is_err());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(client.get_bytes("p3").await.is_err());
        assert!(client.get_bytes("p4").await.is_err());

        // Wait for failed replacements to clear `replacing`.
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot_snapshot(&client, 0).3 || slot_snapshot(&client, 1).3 {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!slot_snapshot(&client, 0).2);
        assert!(!slot_snapshot(&client, 1).2);

        // Network recovers: wait briefly for previous stalled replies to drain, then probe
        // concurrently so fallback spreads 1:1 across both unhealthy slots without static reject.
        stalled.store(false, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(160)).await;
        let (r0, r1) = tokio::join!(client.get_bytes("ok-0"), client.get_bytes("ok-1"));
        assert_eq!(
            r0.expect("fallback probe 0 must succeed").as_deref(),
            Some(b"ok".as_slice())
        );
        assert_eq!(
            r1.expect("fallback probe 1 must succeed").as_deref(),
            Some(b"ok".as_slice())
        );
        assert!(slot_snapshot(&client, 0).2);
        assert!(slot_snapshot(&client, 1).2);
        for i in 2..6 {
            let val = client
                .get_bytes(&format!("ok-{i}"))
                .await
                .expect("recovered pool must serve requests");
            assert_eq!(val.as_deref(), Some(b"ok".as_slice()));
        }
    }

    #[tokio::test]
    async fn evicted_slot_retriggers_replace_after_backoff_when_bypassed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let allow_replace = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let srv_allow = Arc::clone(&allow_replace);
        let srv_accepted = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = srv_accepted.fetch_add(1, Ordering::SeqCst);
                let allow = Arc::clone(&srv_allow);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("SELECT") {
                            if conn_idx >= 2 && !allow.load(Ordering::Acquire) {
                                return;
                            }
                            let _ = wr.write_all(b"+OK\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("GET") {
                            if conn_idx == 0 {
                                return;
                            }
                            let _ = wr.write_all(b"$2\r\nok\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: 2,
            connect_timeout_ms: 500,
            command_timeout_ms: 150,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        // Slot 0 drops -> retries on healthy slot 1; initial replace fails -> enters 300ms backoff.
        assert_eq!(
            client
                .get_bytes("trigger")
                .await
                .expect("retry ok")
                .as_deref(),
            Some(b"ok".as_slice())
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot_snapshot(&client, 0).3 {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(slot_snapshot(&client, 0).0, 0);
        assert!(!slot_snapshot(&client, 0).2);

        // Allow replacements and wait past 300ms backoff; bypassing slot 0 on normal traffic
        // must automatically re-trigger replacement without waiting for 30s keepalive.
        allow_replace.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(SLOT_REPLACE_RETRY_BACKOFF_MS + 30)).await;
        for i in 0..4 {
            assert_eq!(
                client
                    .get_bytes(&format!("bypass-{i}"))
                    .await
                    .expect("healthy traffic ok")
                    .as_deref(),
                Some(b"ok".as_slice())
            );
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot_snapshot(&client, 0).0 < 1 {
            assert!(
                Instant::now() < deadline,
                "bypassed evicted slot did not heal"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(slot_snapshot(&client, 0), (1, 0, true, false));
    }

    async fn spawn_gated_replace_mock_server(
        initial_slots: usize,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<Notify>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active_handshakes = Arc::new(AtomicUsize::new(0));
        let peak_handshakes = Arc::new(AtomicUsize::new(0));
        let replace_handshakes = Arc::new(AtomicUsize::new(0));
        let handshake_gate = Arc::new(Notify::new());
        let accepted = Arc::new(AtomicUsize::new(0));

        let srv_active = Arc::clone(&active_handshakes);
        let srv_peak = Arc::clone(&peak_handshakes);
        let srv_replaces = Arc::clone(&replace_handshakes);
        let srv_gate = Arc::clone(&handshake_gate);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = accepted.fetch_add(1, Ordering::SeqCst);
                let (active, peak, replaces, gate) = (
                    Arc::clone(&srv_active),
                    Arc::clone(&srv_peak),
                    Arc::clone(&srv_replaces),
                    Arc::clone(&srv_gate),
                );
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("SELECT") {
                            if conn_idx >= initial_slots {
                                replaces.fetch_add(1, Ordering::SeqCst);
                                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(cur, Ordering::SeqCst);
                                gate.notified().await;
                                active.fetch_sub(1, Ordering::SeqCst);
                            }
                            let _ = wr.write_all(b"+OK\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });
        (
            addr,
            active_handshakes,
            peak_handshakes,
            replace_handshakes,
            handshake_gate,
        )
    }

    #[tokio::test]
    async fn timeout_replace_cancels_when_slot_heals_before_handshake_and_concurrency_is_bounded() {
        let initial_slots = MAX_CONCURRENT_SLOT_REPLACES + 4;
        let (addr, active_handshakes, peak_handshakes, replace_handshakes, handshake_gate) =
            spawn_gated_replace_mock_server(initial_slots).await;

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: initial_slots,
            connect_timeout_ms: 1_500,
            command_timeout_ms: 80,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        // Trigger timeout eviction across all `initial_slots` slots simultaneously.
        let dedup_ms = compute_dedup_window_ms(Duration::from_millis(80));
        let decay_ms = compute_strike_decay_idle_ms(initial_slots, Duration::from_millis(80));
        let InnerClient::Standalone(standalone) = &*client.inner else {
            panic!("expected standalone client");
        };
        for idx in 0..initial_slots {
            assert!(
                !standalone.slots[idx]
                    .control
                    .record_timeout(0, 1_000, dedup_ms, decay_ms)
            );
            assert!(
                standalone.slots[idx]
                    .control
                    .record_timeout(0, 1_100, dedup_ms, decay_ms)
            );
            RedisClient::spawn_slot_replace(&client.inner, idx, ReplaceReason::Timeout);
        }

        // Wait until the bounded permits are saturated.
        let deadline = Instant::now() + Duration::from_secs(2);
        while active_handshakes.load(Ordering::SeqCst) < MAX_CONCURRENT_SLOT_REPLACES {
            assert!(
                Instant::now() < deadline,
                "expected bounded handshakes to start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            peak_handshakes.load(Ordering::SeqCst),
            MAX_CONCURRENT_SLOT_REPLACES,
            "concurrent slot replacements must never exceed MAX_CONCURRENT_SLOT_REPLACES"
        );

        // Heal one queued slot while permits are held; it must skip reconnect once unblocked.
        let queued_idx = initial_slots - 1;
        standalone.slots[queued_idx].control.record_success(0);

        // Release all gated handshakes.
        for _ in 0..initial_slots {
            handshake_gate.notify_waiters();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while (0..initial_slots).any(|i| slot_snapshot(&client, i).3) {
            assert!(
                Instant::now() < deadline,
                "all slot replacements must settle"
            );
            handshake_gate.notify_waiters();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            peak_handshakes.load(Ordering::SeqCst) <= MAX_CONCURRENT_SLOT_REPLACES,
            "peak concurrent replacements exceeded bound"
        );
        assert!(
            replace_handshakes.load(Ordering::SeqCst) < initial_slots,
            "healed queued timeout slot must skip redundant reconnect"
        );
        assert!(slot_snapshot(&client, queued_idx).2);
        assert!(!slot_snapshot(&client, queued_idx).3);
    }

    #[tokio::test]
    async fn spawn_keepalive_runs_initial_ping_immediately_and_skips_replacing_slots() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pool_size = 4;
        let per_conn_pings: Arc<Vec<AtomicUsize>> =
            Arc::new((0..pool_size).map(|_| AtomicUsize::new(0)).collect());
        let accepted = Arc::new(AtomicUsize::new(0));

        let srv_pings = Arc::clone(&per_conn_pings);
        let srv_accepted = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let conn_idx = srv_accepted.fetch_add(1, Ordering::SeqCst);
                let pings = Arc::clone(&srv_pings);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("PING") {
                            if let Some(counter) = pings.get(conn_idx) {
                                counter.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = wr.write_all(b"+PONG\r\n").await;
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/1"),
            pool_max_size: pool_size,
            connect_timeout_ms: 500,
            command_timeout_ms: 200,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        // Initial keepalive sweep must run immediately without waiting for KEEPALIVE_INTERVAL.
        let deadline = Instant::now() + Duration::from_secs(2);
        while per_conn_pings.iter().any(|c| c.load(Ordering::SeqCst) == 0) {
            assert!(
                Instant::now() < deadline,
                "initial keepalive PING sweep did not hit all slots immediately"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let baseline: Vec<usize> = per_conn_pings
            .iter()
            .map(|c| c.load(Ordering::SeqCst))
            .collect();

        // Mark slot 0 as replacing and run an explicit sweep: slot 0 must be skipped.
        let InnerClient::Standalone(standalone) = &*client.inner else {
            panic!("expected standalone client");
        };
        standalone.slots[0]
            .control
            .replacing_mirror
            .store(true, Ordering::Release);
        RedisClient::run_keepalive_sweep(&client.inner, Duration::from_millis(200)).await;
        standalone.slots[0]
            .control
            .replacing_mirror
            .store(false, Ordering::Release);

        assert_eq!(
            per_conn_pings[0].load(Ordering::SeqCst),
            baseline[0],
            "replacing slot must be skipped during keepalive sweep"
        );
        for idx in 1..pool_size {
            assert_eq!(
                per_conn_pings[idx].load(Ordering::SeqCst),
                baseline[idx] + 1,
                "non-replacing slot {idx} must receive keepalive PING"
            );
        }
    }

    #[tokio::test]
    async fn get_del_bytes_executes_once_and_never_retries_on_disconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let getdel_count = Arc::new(AtomicUsize::new(0));
        let srv_count = Arc::clone(&getdel_count);
        let store: Arc<parking_lot::Mutex<Option<Vec<u8>>>> =
            Arc::new(parking_lot::Mutex::new(Some(b"ticket-secret".to_vec())));
        let srv_store = Arc::clone(&store);

        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let cnt = Arc::clone(&srv_count);
                let st = Arc::clone(&srv_store);
                tokio::spawn(async move {
                    let (rd, mut wr) = sock.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_command(&mut reader).await {
                        let cmd = args.first().map_or("", String::as_str);
                        if cmd.eq_ignore_ascii_case("GETDEL") {
                            let call_num = cnt.fetch_add(1, Ordering::SeqCst);
                            if call_num == 2 {
                                // Drop connection on 3rd GETDEL to verify run_once never retries.
                                return;
                            }
                            let val = st.lock().take();
                            if let Some(bytes) = val {
                                let hdr = format!("${}\r\n", bytes.len());
                                let _ = wr.write_all(hdr.as_bytes()).await;
                                let _ = wr.write_all(&bytes).await;
                                let _ = wr.write_all(b"\r\n").await;
                            } else {
                                let _ = wr.write_all(b"$-1\r\n").await;
                            }
                        } else if cmd.eq_ignore_ascii_case("HELLO") {
                            let _ = wr
                                .write_all(b"-NOPROTO unsupported protocol version\r\n")
                                .await;
                        } else {
                            let _ = wr.write_all(b"+OK\r\n").await;
                        }
                    }
                });
            }
        });

        let cfg = RedisConfig {
            url: format!("redis://{addr}/0"),
            key_prefix: "mztest".to_string(),
            pool_max_size: 2,
            connect_timeout_ms: 500,
            command_timeout_ms: 200,
            ..RedisConfig::default()
        };
        let client = RedisClient::connect_with_config(&cfg)
            .await
            .expect("connect mock redis");

        assert_eq!(
            client.cbpro_snapshot_key("s1", "8001", "fp1"),
            "mztest:cbpro:snap:v1:s1:8001:fp1"
        );
        assert_eq!(
            client.cbpro_singleflight_key("s1", "8001", "fp1"),
            "mztest:cbpro:sf:v1:s1:8001:fp1"
        );

        let first = client
            .get_del_bytes("admin:payload_export_ticket:t1")
            .await
            .expect("first getdel");
        assert_eq!(first.as_deref(), Some(b"ticket-secret".as_slice()));

        let second = client
            .get_del_bytes("admin:payload_export_ticket:t1")
            .await
            .expect("second getdel");
        assert_eq!(second, None);

        let third = client
            .get_del_bytes("admin:payload_export_ticket:t1")
            .await;
        assert!(third.is_err());
        assert_eq!(
            getdel_count.load(Ordering::SeqCst),
            3,
            "GETDEL must execute via run_once without retrying after wire send"
        );
    }
}
