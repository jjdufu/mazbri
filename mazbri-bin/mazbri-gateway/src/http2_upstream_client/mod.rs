// [不可更改] 内部数据面通信铁律（见 AGENTS.md §一.4）：
// Gateway ↔ Bypass 及内部上游统一采用 DNS / K8s Service / VIP 逻辑寻址 + TCP 动态 mTLS 长连接池。
// 严禁引入 unix:// (UDS + h2c) 分支或跨容器共享 socket 挂载，禁止破坏多副本 / K8s Deployment 独立扩缩容与 mTLS 零信任边界。

use arc_swap::ArcSwap;
use dashmap::DashMap;
use hyper_util::rt::TokioIo;
use mazbri_core::CoreError;
use mazbri_tls::{
    ManagedCertHandle, ManagedCertificate, TlsConfig, TlsConnector, resolve_connect_target,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tonic::Request;
use tonic::transport::{Channel, Endpoint};
use tonic_prost::ProstCodec;

use crate::gateway::metrics::{
    GATEWAY_UPSTREAM_H2_CONNECT_SECONDS, GATEWAY_UPSTREAM_H2_CONNECTS_TOTAL,
    GATEWAY_UPSTREAM_H2_ERRORS_TOTAL, GATEWAY_UPSTREAM_H2_READY_WAIT_SECONDS,
    GATEWAY_UPSTREAM_H2_STREAMS_IN_USE, classify_h2_error,
};
use crate::upstream_contract::grpc_path_for_contract;
use mazbri_upstream_contracts::BYPASS_WARMUP_PATH;
use mazbri_upstream_contracts::shared::{
    HttpUpstreamRequest, HttpUpstreamResponse, InvokeRequest, InvokeResponse, WarmupRequest,
    WarmupResponse,
};
use moka::sync::Cache;
use parking_lot::RwLock;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GRPC_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const SLOT_CONFIG_HINT_CAPACITY: u64 = 4_096;
/// 严格小于 bypass 侧 `CONFIG_CACHE_IDLE` (600s)，留 60s 安全窗口。
const SLOT_CONFIG_HINT_IDLE: Duration = Duration::from_secs(540);

pub type SlotRefreshWarmupFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;
pub type SlotRefreshWarmupHook =
    Arc<dyn Fn(String, Arc<PooledChannel>) -> SlotRefreshWarmupFuture + Send + Sync + 'static>;

struct StreamInUseGuard(prometheus::IntGauge);

impl StreamInUseGuard {
    fn acquire(gauge: prometheus::IntGauge) -> Self {
        gauge.inc();
        Self(gauge)
    }
}

impl Drop for StreamInUseGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// Default HTTP/2 connections per upstream endpoint; requests are spread round-robin so one
/// connection's head-of-line / single-task scheduling no longer bounds the hop tail.
pub const CHANNELS_PER_ENDPOINT: usize = 16;
/// Refresh starts this fraction (1/N) of the TTL before expiry, in the background.
const REFRESH_LEAD_DIVISOR: u64 = 10;

/// 单条 HTTP/2 长连接及其独立生命周期与预绑定指标句柄。
pub struct PooledChannel {
    channel: Channel,
    created_at: Instant,
    refreshing: AtomicBool,
    ready_wait_hist: prometheus::Histogram,
    streams_in_use_gauge: prometheus::IntGauge,
    pushed_supplier_hashes: Cache<Arc<str>, ()>,
    pushed_egress_hashes: Cache<Arc<str>, ()>,
}

impl PooledChannel {
    fn new(channel: Channel, endpoint: &str) -> Self {
        Self {
            channel,
            created_at: Instant::now(),
            refreshing: AtomicBool::new(false),
            ready_wait_hist: GATEWAY_UPSTREAM_H2_READY_WAIT_SECONDS.with_label_values(&[endpoint]),
            streams_in_use_gauge: GATEWAY_UPSTREAM_H2_STREAMS_IN_USE.with_label_values(&[endpoint]),
            pushed_supplier_hashes: Cache::builder()
                .max_capacity(SLOT_CONFIG_HINT_CAPACITY)
                .time_to_idle(SLOT_CONFIG_HINT_IDLE)
                .build(),
            pushed_egress_hashes: Cache::builder()
                .max_capacity(SLOT_CONFIG_HINT_CAPACITY)
                .time_to_idle(SLOT_CONFIG_HINT_IDLE)
                .build(),
        }
    }

    /// 查询该连接槽位是否已向对端 bypass 推送过指定 `supplier_hash`（使用 `.get()` 刷新 moka 空闲续期）。
    #[must_use]
    pub fn has_pushed_supplier_hash(&self, hash: &str) -> bool {
        self.pushed_supplier_hashes.get(hash).is_some()
    }

    /// 查询该连接槽位是否已向对端 bypass 推送过指定 `egress_hash`（使用 `.get()` 刷新 moka 空闲续期）。
    #[must_use]
    pub fn has_pushed_egress_hash(&self, hash: &str) -> bool {
        self.pushed_egress_hashes.get(hash).is_some()
    }

    /// 标记指定配置 hash 已在对端 bypass 缓存落位。
    pub fn mark_config_pushed(&self, supplier_hash: &Arc<str>, egress_hash: &Arc<str>) {
        if !supplier_hash.is_empty() {
            self.pushed_supplier_hashes
                .insert(Arc::clone(supplier_hash), ());
        }
        if !egress_hash.is_empty() {
            self.pushed_egress_hashes
                .insert(Arc::clone(egress_hash), ());
        }
    }

    /// 遇到远端 `CONFIG_CACHE_MISS` 时作废槽位本地 hash 提示缓存。
    pub fn invalidate_config_hashes(&self, supplier_hash: &str, egress_hash: &str) {
        if !supplier_hash.is_empty() {
            self.pushed_supplier_hashes.invalidate(supplier_hash);
        }
        if !egress_hash.is_empty() {
            self.pushed_egress_hashes.invalidate(egress_hash);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(endpoint: &str) -> Self {
        let ch = Endpoint::from_static("http://127.0.0.1:9").connect_lazy();
        Self::new(ch, endpoint)
    }
}

/// A set of lock-free single-slot swappable channels to one endpoint.
struct ChannelSet {
    channels: Vec<ArcSwap<PooledChannel>>,
    next: AtomicUsize,
    started_at: Instant,
    last_used_secs: AtomicU64,
}

impl ChannelSet {
    fn new(channels: Vec<PooledChannel>) -> Self {
        Self {
            channels: channels.into_iter().map(ArcSwap::from_pointee).collect(),
            next: AtomicUsize::new(0),
            started_at: Instant::now(),
            last_used_secs: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        self.last_used_secs
            .store(self.started_at.elapsed().as_secs(), Ordering::Relaxed);
    }

    fn pick_with_index(&self) -> (usize, Arc<PooledChannel>) {
        let slot_idx = self.next.fetch_add(1, Ordering::Relaxed) % self.channels.len();
        (slot_idx, self.channels[slot_idx].load_full())
    }
}

/// Per-slot staggered refresh threshold in seconds: spreads slot reconnects evenly across
/// `[ttl_secs - lead, ttl_secs)` so only one connection refreshes at a time.
fn slot_refresh_threshold_secs(slot_idx: usize, count: usize, ttl_secs: u64) -> u64 {
    let lead = (ttl_secs / REFRESH_LEAD_DIVISOR).max(1);
    let slot_u64 = u64::try_from(slot_idx).unwrap_or(0);
    let count_u64 = u64::try_from(count.max(1)).unwrap_or(1);
    ttl_secs
        .saturating_sub(lead)
        .saturating_add(slot_u64.saturating_mul(lead) / count_u64)
}

#[derive(Clone)]
pub struct UpstreamHttp2ClientPool {
    clients: Arc<DashMap<String, Arc<ChannelSet>>>,
    connect_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    client_ttl_secs: u64,
    channels_per_endpoint: usize,
    client_cert: ManagedCertificate,
    cert_handle: Option<ManagedCertHandle>,
    tls_config: TlsConfig,
    slot_refresh_warmup_hook: Arc<RwLock<Option<SlotRefreshWarmupHook>>>,
}

impl UpstreamHttp2ClientPool {
    #[must_use]
    pub fn new(client_cert: &ManagedCertificate, client_ttl_secs: u64) -> Self {
        Self {
            clients: Arc::new(DashMap::new()),
            connect_locks: Arc::new(DashMap::new()),
            client_ttl_secs: client_ttl_secs.max(1),
            channels_per_endpoint: CHANNELS_PER_ENDPOINT,
            client_cert: client_cert.clone(),
            cert_handle: None,
            tls_config: TlsConfig::default(),
            slot_refresh_warmup_hook: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_slot_refresh_warmup_hook(&self, hook: SlotRefreshWarmupHook) {
        *self.slot_refresh_warmup_hook.write() = Some(hook);
    }

    fn slot_refresh_warmup_hook(&self) -> Option<SlotRefreshWarmupHook> {
        self.slot_refresh_warmup_hook.read().clone()
    }

    #[must_use]
    pub fn with_cert_handle(mut self, handle: ManagedCertHandle) -> Self {
        self.cert_handle = Some(handle);
        self
    }

    #[must_use]
    pub fn with_tls_config(mut self, tls_config: TlsConfig) -> Self {
        self.tls_config = tls_config;
        self
    }

    #[must_use]
    pub fn with_channels_per_endpoint(mut self, channels: usize) -> Self {
        self.channels_per_endpoint = channels.clamp(1, 128);
        self
    }

    /// Hot path: never rebuilds synchronously once a set exists. Near/after TTL the old
    /// set keeps serving while a background task builds and swaps in a new one.
    ///
    /// # Errors
    ///
    /// 首次建连或 TLS 握手失败时返回错误。
    pub async fn pick_slot(
        &self,
        contract_id: &str,
        endpoint: &str,
    ) -> Result<Arc<PooledChannel>, CoreError> {
        let set = self.clients.get(endpoint).map(|e| Arc::clone(e.value()));
        if let Some(set) = set {
            set.touch();
            let (slot_idx, slot) = set.pick_with_index();
            let slot_refresh_at =
                slot_refresh_threshold_secs(slot_idx, set.channels.len(), self.client_ttl_secs);
            if slot.created_at.elapsed().as_secs() >= slot_refresh_at
                && !slot.refreshing.swap(true, Ordering::AcqRel)
            {
                let pool = self.clone();
                let (contract, ep) = (contract_id.to_string(), endpoint.to_string());
                let set_for_task = Arc::clone(&set);
                let old_slot = Arc::clone(&slot);
                tokio::spawn(async move {
                    match pool.connect_slot(&contract, &ep, "refresh").await {
                        Ok(new_slot) => {
                            let new_slot = Arc::new(new_slot);
                            if let Some(hook) = pool.slot_refresh_warmup_hook() {
                                hook(ep.clone(), Arc::clone(&new_slot)).await;
                            }
                            set_for_task.channels[slot_idx].store(new_slot);
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                endpoint = %ep,
                                slot_idx,
                                "background upstream slot refresh failed; keep old channel"
                            );
                            old_slot.refreshing.store(false, Ordering::Release);
                        }
                    }
                });
            }
            return Ok(slot);
        }
        let connect_gate = Arc::clone(
            self.connect_locks
                .entry(endpoint.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .value(),
        );
        let result = {
            let _guard = connect_gate.lock().await;
            if let Some(existing) = self.clients.get(endpoint).map(|e| Arc::clone(e.value())) {
                existing.touch();
                Ok(existing.pick_with_index().1)
            } else {
                let new_set = Arc::new(self.connect_set(contract_id, endpoint, "initial").await?);
                self.clients
                    .insert(endpoint.to_string(), Arc::clone(&new_set));
                new_set.touch();
                Ok(new_set.pick_with_index().1)
            }
        };
        self.connect_locks
            .remove_if(endpoint, |_, gate| Arc::strong_count(gate) <= 2);
        result
    }

    async fn connect_slot(
        &self,
        contract_id: &str,
        endpoint: &str,
        reason: &str,
    ) -> Result<PooledChannel, CoreError> {
        let started = Instant::now();
        let result = self.connect_one(contract_id, endpoint).await;
        let label = if result.is_ok() { "ok" } else { "error" };
        GATEWAY_UPSTREAM_H2_CONNECT_SECONDS
            .with_label_values(&[endpoint, label])
            .observe(started.elapsed().as_secs_f64());
        GATEWAY_UPSTREAM_H2_CONNECTS_TOTAL
            .with_label_values(&[endpoint, reason, label])
            .inc();
        result.map(|ch| PooledChannel::new(ch, endpoint))
    }

    async fn connect_set(
        &self,
        contract_id: &str,
        endpoint: &str,
        reason: &str,
    ) -> Result<ChannelSet, CoreError> {
        let count = self.channels_per_endpoint.max(1);
        let futs = (0..count).map(|_| self.connect_slot(contract_id, endpoint, reason));
        let channels = futures::future::try_join_all(futs).await?;
        Ok(ChannelSet::new(channels))
    }

    async fn connect_one(&self, contract_id: &str, endpoint: &str) -> Result<Channel, CoreError> {
        let target = resolve_connect_target(endpoint)
            .await
            .map_err(mazbri_tls::TlsError::into_core)?;

        let server_name = target.server_name.clone().ok_or_else(|| {
            CoreError::Config(format!(
                "upstream endpoint {endpoint} requires a DNS server name for mTLS"
            ))
        })?;

        let handle = self
            .cert_handle
            .clone()
            .unwrap_or_else(|| ManagedCertHandle::from_certificate(self.client_cert.clone()));
        let tls_connector = TlsConnector::new_h2(&handle, &self.tls_config, &server_name)
            .map_err(mazbri_tls::TlsError::into_core)?;
        let socket_addr = target.socket_addr;
        let server_name_for_connect = server_name.clone();

        let endpoint_uri = format!("http://{}", target.display_addr);
        let endpoint_obj = Endpoint::from_shared(endpoint_uri.clone())
            .map_err(|error| CoreError::Config(error.to_string()))?
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .initial_connection_window_size(Some(4 * 1024 * 1024))
            .initial_stream_window_size(Some(1024 * 1024))
            .http2_keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true)
            .tcp_keepalive(Some(Duration::from_secs(30)));

        tracing::info!(
            contract_id = contract_id,
            endpoint = %target.display_addr,
            server_name = %server_name,
            "Creating new upstream HTTP/2 client (dynamic mTLS with revocation check)"
        );

        let channel = endpoint_obj
            .connect_with_connector(tower::service_fn(move |_uri: http::Uri| {
                let connector = tls_connector.clone();
                let sni = server_name_for_connect.clone();
                async move {
                    let tls_stream = connector
                        .connect_with_server_name(socket_addr, Some(&sni))
                        .await
                        .map_err(|err| std::io::Error::other(err.to_string()))?;
                    Ok::<_, std::io::Error>(TokioIo::new(tls_stream))
                }
            }))
            .await
            .map_err(|error| CoreError::Network(error.to_string()))?;

        tracing::info!(
            contract_id = contract_id,
            endpoint = %target.display_addr,
            server_name = %server_name,
            "upstream HTTP/2 client connected (mTLS)"
        );
        Ok(channel)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn warmup_endpoint(&self, endpoint: &str) -> Result<(), CoreError> {
        let _ = self.pick_slot("warmup", endpoint).await?;
        Ok(())
    }

    /// 按契约 ID 调用上游 Execute。
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn execute_request(
        &self,
        contract_id: &str,
        endpoint: &str,
        request: HttpUpstreamRequest,
    ) -> Result<HttpUpstreamResponse, CoreError> {
        let slot = self.pick_slot(contract_id, endpoint).await?;
        self.call_on_slot::<HttpUpstreamRequest, HttpUpstreamResponse>(
            &slot,
            contract_id,
            endpoint,
            request,
        )
        .await
    }

    /// 获取指定 endpoint 当前连接池内的全部 H2 槽位（供全槽位预热与配置提示同步使用）。
    #[must_use]
    pub fn all_slots_for_endpoint(&self, endpoint: &str) -> Vec<Arc<PooledChannel>> {
        let Some(set) = self.clients.get(endpoint).map(|e| Arc::clone(e.value())) else {
            return Vec::new();
        };
        set.channels.iter().map(ArcSwap::load_full).collect()
    }

    /// 在指定连接槽位上执行 `BypassHttpProxyService/Warmup`。
    ///
    /// # Errors
    ///
    /// 传输层连接或 gRPC 调用失败时返回错误。
    pub async fn warmup_bypass_on_slot(
        &self,
        slot: &PooledChannel,
        endpoint: &str,
        request: WarmupRequest,
    ) -> Result<WarmupResponse, CoreError> {
        self.call_path_on_slot::<WarmupRequest, WarmupResponse>(
            slot,
            BYPASS_WARMUP_PATH,
            endpoint,
            request,
        )
        .await
    }

    /// 在指定连接槽位上执行 `BypassHttpProxyService/Execute`。
    ///
    /// # Errors
    ///
    /// 契约未知或传输层失败时返回错误。
    pub async fn execute_invoke_on_slot(
        &self,
        slot: &PooledChannel,
        contract_id: &str,
        endpoint: &str,
        request: InvokeRequest,
    ) -> Result<InvokeResponse, CoreError> {
        self.call_on_slot::<InvokeRequest, InvokeResponse>(slot, contract_id, endpoint, request)
            .await
    }

    /// Shared unary call with pool metrics: ready-wait, in-use streams, error kinds.
    async fn call_on_slot<Req, Resp>(
        &self,
        slot: &PooledChannel,
        contract_id: &str,
        endpoint: &str,
        request: Req,
    ) -> Result<Resp, CoreError>
    where
        Req: tonic_prost::prost::Message + Send + Sync + 'static,
        Resp: tonic_prost::prost::Message + Default + Send + Sync + 'static,
    {
        let grpc_path = grpc_path_for_contract(contract_id)?;
        self.call_path_on_slot(slot, grpc_path, endpoint, request)
            .await
    }

    async fn call_path_on_slot<Req, Resp>(
        &self,
        slot: &PooledChannel,
        grpc_path: &'static str,
        endpoint: &str,
        request: Req,
    ) -> Result<Resp, CoreError>
    where
        Req: tonic_prost::prost::Message + Send + Sync + 'static,
        Resp: tonic_prost::prost::Message + Default + Send + Sync + 'static,
    {
        let path = http::uri::PathAndQuery::from_static(grpc_path);

        let mut client = tonic::client::Grpc::new(slot.channel.clone())
            .max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_GRPC_MESSAGE_BYTES);
        let ready_started = Instant::now();
        let ready = client.ready().await;
        slot.ready_wait_hist
            .observe(ready_started.elapsed().as_secs_f64());
        ready.map_err(|error| {
            let msg = format!("{error:?}");
            GATEWAY_UPSTREAM_H2_ERRORS_TOTAL
                .with_label_values(&[endpoint, "ready", classify_h2_error(&msg)])
                .inc();
            CoreError::Network(error.to_string())
        })?;
        let codec = ProstCodec::<Req, Resp>::default();
        let _in_use_guard = StreamInUseGuard::acquire(slot.streams_in_use_gauge.clone());
        let response = client.unary(Request::new(request), path, codec).await;
        let response = response.map_err(|status| {
            let msg = format!("{} {:?}", status.message(), status);
            GATEWAY_UPSTREAM_H2_ERRORS_TOTAL
                .with_label_values(&[endpoint, "call", classify_h2_error(&msg)])
                .inc();
            CoreError::Network(status.to_string())
        })?;
        Ok(response.into_inner())
    }

    pub fn cleanup_stale(&self) {
        let idle_limit = self.client_ttl_secs.saturating_mul(2);
        let removed_count = self
            .clients
            .iter()
            .filter(|entry| {
                entry
                    .started_at
                    .elapsed()
                    .as_secs()
                    .saturating_sub(entry.last_used_secs.load(Ordering::Relaxed))
                    >= idle_limit
            })
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>()
            .into_iter()
            .inspect(|key| {
                self.clients.remove(key);
            })
            .count();
        if removed_count > 0 {
            tracing::info!(removed_count, "Cleaned up stale upstream HTTP/2 clients");
        }
    }

    #[must_use]
    pub fn spawn_cleanup_task(&self) -> tokio::task::JoinHandle<()> {
        let pool = self.clone();
        let ttl_secs = self.client_ttl_secs;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(ttl_secs));
            loop {
                interval.tick().await;
                pool.cleanup_stale();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CHANNELS_PER_ENDPOINT, ChannelSet, GATEWAY_UPSTREAM_H2_STREAMS_IN_USE, PooledChannel,
        StreamInUseGuard, slot_refresh_threshold_secs,
    };
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tonic::transport::Endpoint;

    fn dummy_slot(endpoint: &str) -> PooledChannel {
        let ch = Endpoint::from_static("http://127.0.0.1:9").connect_lazy();
        PooledChannel::new(ch, endpoint)
    }

    #[test]
    fn stream_in_use_guard_decrements_on_drop() {
        let gauge = GATEWAY_UPSTREAM_H2_STREAMS_IN_USE.with_label_values(&["https://unit-test:9"]);
        let baseline = gauge.get();
        {
            let _guard = StreamInUseGuard::acquire(gauge.clone());
            assert_eq!(gauge.get(), baseline + 1);
        }
        assert_eq!(gauge.get(), baseline);
    }

    #[test]
    fn slot_refresh_thresholds_stagger_monotonically_across_16_slots() {
        let ttl = 1800;
        let thresholds: Vec<u64> = (0..CHANNELS_PER_ENDPOINT)
            .map(|idx| slot_refresh_threshold_secs(idx, CHANNELS_PER_ENDPOINT, ttl))
            .collect();
        assert_eq!(thresholds[0], 1620);
        assert!(*thresholds.last().expect("non-empty") < ttl);
        for pair in thresholds.windows(2) {
            assert!(pair[0] < pair[1], "expected strict stagger: {thresholds:?}");
        }
        assert_eq!(slot_refresh_threshold_secs(0, 1, 0), 0);
    }

    #[tokio::test]
    async fn channel_set_idle_tracking_distinguishes_active_and_stale() {
        let mut stale_set = ChannelSet::new(vec![dummy_slot("https://stale:9")]);
        stale_set.started_at = Instant::now()
            .checked_sub(Duration::from_secs(100))
            .expect("sub");
        stale_set.last_used_secs.store(10, Ordering::Relaxed);
        let stale_idle = stale_set
            .started_at
            .elapsed()
            .as_secs()
            .saturating_sub(stale_set.last_used_secs.load(Ordering::Relaxed));
        assert!(stale_idle >= 60);

        stale_set.touch();
        let active_idle = stale_set
            .started_at
            .elapsed()
            .as_secs()
            .saturating_sub(stale_set.last_used_secs.load(Ordering::Relaxed));
        assert!(active_idle < 5);
    }
}
