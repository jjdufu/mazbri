//! 启动期下游连接预热：后台任务、指数退避、直到成功。
//!
//! 下游（ratelimit/auth/billing/cache/cbpro/bypass 及直连上游）可能晚于 gateway
//! 就绪，甚至在另一台主机上；预热不能依赖启动顺序，也不能阻塞 gateway 启动。
use crate::auth::TenantStatusAndWhitelistCache;
use crate::cbpro_client::CBProClient;
use crate::config::{BypassWarmupConfig, ServicesConfig};
use crate::http2_upstream_client::{PooledChannel, UpstreamHttp2ClientPool};
use crate::route_source::GatewayRouteEngine;
use crate::tarpc_client::TarpcClientPool;
use arc_swap::ArcSwap;
use mazbri_core::{CoreError, ServiceName};
use mazbri_upstream_contracts::shared::WarmupRequest;
use std::collections::HashMap;
use std::future::Future;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 退避策略：0.5s 起步、逐次翻倍、上限 30s；前 `warn_after` 次失败记 DEBUG，之后记 WARN。
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    pub warn_after: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(500),
            max: Duration::from_secs(30),
            warn_after: 5,
        }
    }
}

impl Backoff {
    /// 第 `attempt` 次失败（从 0 开始）后的等待时长。
    #[must_use]
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
        self.initial.saturating_mul(factor).min(self.max)
    }
}

/// 下游暂不可达（DNS 未注册、端口未监听、连接被重置等）视为可重试；配置类错误不重试。
#[must_use]
pub fn is_transient(error: &CoreError) -> bool {
    match error {
        CoreError::Io(io_error) => matches!(
            io_error.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::TimedOut
                | ErrorKind::WouldBlock
                | ErrorKind::Interrupted
                | ErrorKind::UnexpectedEof
        ),
        // DNS 解析失败经 `TlsError::into_core` 映射为 Network。
        CoreError::Network(_) | CoreError::ServiceUnavailable { .. } => true,
        // TCP 建连/握手阶段失败只以字符串形式上抛。
        CoreError::Tls(message) => {
            let message = message.to_ascii_lowercase();
            [
                "connection refused",
                "connection reset",
                "broken pipe",
                "timed out",
                "temporary failure",
                "i/o timeout",
                "tcp connect failed",
            ]
            .iter()
            .any(|needle| message.contains(needle))
        }
        _ => false,
    }
}

/// 反复执行 `op` 直到成功；不可重试错误记 WARN 后放弃。返回最终是否成功。
pub async fn warmup_until_ready<F, Fut>(label: &str, addr: &str, backoff: Backoff, op: F) -> bool
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), CoreError>>,
{
    let mut attempt: u32 = 0;
    loop {
        match op().await {
            Ok(()) => {
                tracing::info!(service = %label, addr = %addr, attempts = attempt + 1, "Warmup succeeded");
                return true;
            }
            Err(error) if is_transient(&error) => {
                let delay = backoff.delay(attempt);
                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                if attempt < backoff.warn_after {
                    tracing::debug!(service = %label, addr = %addr, attempt = attempt + 1, delay_ms, error = %error, "Warmup failed; retrying");
                } else {
                    tracing::warn!(service = %label, addr = %addr, attempt = attempt + 1, delay_ms, error = %error, "Warmup still failing; retrying");
                }
                tokio::time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
            }
            Err(error) => {
                tracing::warn!(service = %label, addr = %addr, error = %error, "Warmup failed with non-retryable error; giving up");
                return false;
            }
        }
    }
}

async fn probe_tarpc_health(
    pool: TarpcClientPool,
    url: &str,
    kind: TarpcWarmupKind,
) -> Result<(), CoreError> {
    match kind {
        TarpcWarmupKind::Ratelimit => {
            let client = pool.get_ratelimit_client(url).await?;
            client
                .health(tarpc::context::current())
                .await
                .map_err(|error| CoreError::Network(error.to_string()))?;
        }
        TarpcWarmupKind::Auth => {
            let client = pool.get_auth_client(url).await?;
            client
                .health(tarpc::context::current())
                .await
                .map_err(|error| CoreError::Network(error.to_string()))?;
        }
        TarpcWarmupKind::Billing => {
            let client = pool.get_billing_client(url).await?;
            client
                .health(tarpc::context::current())
                .await
                .map_err(|error| CoreError::Network(error.to_string()))?;
        }
        TarpcWarmupKind::Cache => {
            let client = pool.get_cache_client(url).await?;
            client
                .health(tarpc::context::current())
                .await
                .map_err(|error| CoreError::Network(error.to_string()))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum TarpcWarmupKind {
    Ratelimit,
    Auth,
    Billing,
    Cache,
}

fn spawn_tarpc_warmups(tarpc_pool: &TarpcClientPool, services: &ServicesConfig, backoff: Backoff) {
    let targets: [(&'static str, String, TarpcWarmupKind); 4] = [
        (
            ServiceName::Ratelimit.as_str(),
            services.ratelimit.url().to_owned(),
            TarpcWarmupKind::Ratelimit,
        ),
        (
            ServiceName::Auth.as_str(),
            services.auth.url().to_owned(),
            TarpcWarmupKind::Auth,
        ),
        (
            ServiceName::Billing.as_str(),
            services.billing.url().to_owned(),
            TarpcWarmupKind::Billing,
        ),
        (
            ServiceName::Cache.as_str(),
            services.cache.url().to_owned(),
            TarpcWarmupKind::Cache,
        ),
    ];
    for (label, url, kind) in targets {
        let pool = tarpc_pool.clone();
        tokio::spawn(async move {
            warmup_until_ready(label, &url, backoff, || {
                let pool = pool.clone();
                let url = url.clone();
                async move { probe_tarpc_health(pool, &url, kind).await }
            })
            .await;
        });
    }
}

/// cbpro 只提供 `CBProService`：与业务调用共用 [`CBProClient`] 及其缓存通道探测 `health`。
pub fn spawn_cbpro_warmup(client: CBProClient) {
    let backoff = Backoff::default();
    tokio::spawn(async move {
        let url = client.url().to_owned();
        warmup_until_ready(ServiceName::Cbpro.as_str(), &url, backoff, || {
            let client = client.clone();
            async move { client.health_check().await.map_err(CoreError::Network) }
        })
        .await;
    });
}

/// 启动期或首轮查库暂态失败后，后台指数退避预热全量租户活性与 IP 白名单快照。
pub fn spawn_tenant_security_warmup(tenant_security: TenantStatusAndWhitelistCache) {
    let backoff = Backoff::default();
    tokio::spawn(async move {
        warmup_until_ready("tenant-security", "postgres", backoff, || {
            let cache = tenant_security.clone();
            async move {
                cache
                    .warm_all_tenants()
                    .await
                    .map(|_| ())
                    .map_err(CoreError::Network)
            }
        })
        .await;
    });
}

/// 为每个下游各起一个后台预热任务，立即返回，不阻塞启动。
pub fn spawn_warmups(
    tarpc_pool: &TarpcClientPool,
    upstream_pool: &UpstreamHttp2ClientPool,
    services: &ServicesConfig,
    direct_upstream_urls: Vec<String>,
) {
    let backoff = Backoff::default();
    // Connect + cheap `health` RPC so instrumented client edges appear without
    // waiting for business traffic. Request-path balance/usage still uses the
    // in-process billing library; this exercises the tarpc client pool.
    spawn_tarpc_warmups(tarpc_pool, services, backoff);

    let mut http2_targets: Vec<(String, String)> = direct_upstream_urls
        .into_iter()
        .map(|url| ("route-upstream".to_owned(), url))
        .collect();
    if let Some(bypass) = services.bypass.as_ref() {
        // transparent 出站走 bypass：预热与 execute 相同的 endpoint 形式，避免首包冷握手。
        http2_targets.push((
            ServiceName::Bypass.as_str().to_owned(),
            format!("https://{}", bypass.url()),
        ));
    } else {
        tracing::info!("No bypass_url configured; skip bypass HTTP/2 warmup");
    }
    for (label, endpoint) in http2_targets {
        let pool = upstream_pool.clone();
        tokio::spawn(async move {
            warmup_until_ready(&label, &endpoint, backoff, || {
                pool.warmup_endpoint(&endpoint)
            })
            .await;
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BypassWarmupScope {
    All,
    KeepaliveOnly,
}

type ConfigHashPair = (Arc<str>, Arc<str>);

#[derive(Default)]
struct BypassWarmupRoundStats {
    slots: usize,
    unique_instances: usize,
    channels: usize,
    tokens_warmed: u32,
    ws_connections_warmed: u32,
    failed: u32,
    succeeded_slots: usize,
}

fn apply_slot_warmup_response(
    slot: &PooledChannel,
    resp: mazbri_upstream_contracts::shared::WarmupResponse,
    hash_map: &HashMap<String, ConfigHashPair>,
    warmed_instances: &mut HashMap<String, Vec<ConfigHashPair>>,
    skip_instance_ids: &mut Vec<String>,
    stats: &mut BypassWarmupRoundStats,
) {
    stats.succeeded_slots += 1;
    if resp.already_warmed {
        if let Some(cached_pairs) = warmed_instances.get(&resp.instance_id) {
            for (sh, eh) in cached_pairs {
                slot.mark_config_pushed(sh, eh);
            }
        }
        return;
    }
    let mut cached_pairs = Vec::with_capacity(resp.results.len());
    for r in &resp.results {
        if r.config_cached
            && let Some((sh, eh)) = hash_map.get(&r.channel_id)
        {
            slot.mark_config_pushed(sh, eh);
            cached_pairs.push((Arc::clone(sh), Arc::clone(eh)));
        }
        if r.token_warmed {
            stats.tokens_warmed = stats.tokens_warmed.saturating_add(1);
        }
        stats.ws_connections_warmed = stats
            .ws_connections_warmed
            .saturating_add(r.ws_connections_warmed);
    }
    stats.failed = stats.failed.saturating_add(resp.failed);
    if !resp.instance_id.is_empty() && !warmed_instances.contains_key(&resp.instance_id) {
        skip_instance_ids.push(resp.instance_id.clone());
        warmed_instances.insert(resp.instance_id, cached_pairs);
    }
}

fn log_bypass_warmup_round(
    endpoint: &str,
    scope: BypassWarmupScope,
    stats: &BypassWarmupRoundStats,
    elapsed_ms: u64,
) {
    if scope == BypassWarmupScope::All || stats.failed > 0 {
        tracing::info!(
            endpoint = %endpoint,
            slots = stats.slots,
            succeeded_slots = stats.succeeded_slots,
            unique_instances = stats.unique_instances,
            channels = stats.channels,
            tokens_warmed = stats.tokens_warmed,
            ws_connections_warmed = stats.ws_connections_warmed,
            failed = stats.failed,
            elapsed_ms,
            "Bypass channel warmup completed"
        );
    } else {
        tracing::debug!(
            endpoint = %endpoint,
            slots = stats.slots,
            unique_instances = stats.unique_instances,
            channels = stats.channels,
            tokens_warmed = stats.tokens_warmed,
            ws_connections_warmed = stats.ws_connections_warmed,
            elapsed_ms,
            "Bypass channel keepalive warmup completed"
        );
    }
}

async fn warm_single_slot_for_refresh(
    pool: &UpstreamHttp2ClientPool,
    endpoint: &str,
    slot: &PooledChannel,
    route_engine: &Arc<ArcSwap<GatewayRouteEngine>>,
    cfg: &BypassWarmupConfig,
) {
    let entries = route_engine
        .load()
        .unique_transparent_warmup_items(cfg.ws_connections_per_channel);
    if entries.is_empty() {
        return;
    }
    let hash_map: HashMap<String, (Arc<str>, Arc<str>)> = entries
        .iter()
        .map(|e| {
            (
                e.item.channel_id.clone(),
                (Arc::clone(&e.supplier_hash), Arc::clone(&e.egress_hash)),
            )
        })
        .collect();
    let req = WarmupRequest {
        channels: entries.into_iter().map(|e| e.item).collect(),
        timeout_ms: cfg.timeout_ms,
        skip_instance_ids: Vec::new(),
    };
    match pool.warmup_bypass_on_slot(slot, endpoint, req).await {
        Ok(resp) => {
            for r in &resp.results {
                if r.config_cached
                    && let Some((sh, eh)) = hash_map.get(&r.channel_id)
                {
                    slot.mark_config_pushed(sh, eh);
                }
            }
            tracing::debug!(
                endpoint = %endpoint,
                instance_id = %resp.instance_id,
                succeeded = resp.succeeded,
                failed = resp.failed,
                "Background refreshed bypass H2 slot warmed before swap-in"
            );
        }
        Err(error) => {
            tracing::warn!(
                endpoint = %endpoint,
                %error,
                "Background refreshed bypass H2 slot warmup failed; slot will warm on first request"
            );
        }
    }
}

async fn run_bypass_warmup_round(
    pool: &UpstreamHttp2ClientPool,
    endpoint: &str,
    route_engine: &Arc<ArcSwap<GatewayRouteEngine>>,
    cfg: &BypassWarmupConfig,
    scope: BypassWarmupScope,
) -> BypassWarmupRoundStats {
    let started = Instant::now();
    let slots = pool.all_slots_for_endpoint(endpoint);
    if slots.is_empty() {
        return BypassWarmupRoundStats::default();
    }
    let all_entries = route_engine
        .load()
        .unique_transparent_warmup_items(cfg.ws_connections_per_channel);
    let entries: Vec<_> = match scope {
        BypassWarmupScope::All => all_entries,
        BypassWarmupScope::KeepaliveOnly => all_entries
            .into_iter()
            .filter(|e| e.needs_keepalive)
            .collect(),
    };
    if entries.is_empty() {
        return BypassWarmupRoundStats {
            slots: slots.len(),
            succeeded_slots: slots.len(),
            ..BypassWarmupRoundStats::default()
        };
    }

    let hash_map: HashMap<String, ConfigHashPair> = entries
        .iter()
        .map(|e| {
            (
                e.item.channel_id.clone(),
                (Arc::clone(&e.supplier_hash), Arc::clone(&e.egress_hash)),
            )
        })
        .collect();
    let items: Vec<_> = entries.into_iter().map(|e| e.item).collect();
    let mut stats = BypassWarmupRoundStats {
        slots: slots.len(),
        channels: items.len(),
        ..BypassWarmupRoundStats::default()
    };

    let mut warmed_instances: HashMap<String, Vec<ConfigHashPair>> = HashMap::new();
    let mut skip_instance_ids: Vec<String> = Vec::new();

    for slot in &slots {
        let req = WarmupRequest {
            channels: items.clone(),
            timeout_ms: cfg.timeout_ms,
            skip_instance_ids: skip_instance_ids.clone(),
        };
        match pool.warmup_bypass_on_slot(slot, endpoint, req).await {
            Ok(resp) => apply_slot_warmup_response(
                slot,
                resp,
                &hash_map,
                &mut warmed_instances,
                &mut skip_instance_ids,
                &mut stats,
            ),
            Err(error) => {
                stats.failed = stats.failed.saturating_add(1);
                tracing::warn!(
                    endpoint = %endpoint,
                    %error,
                    "Bypass warmup RPC failed on H2 slot"
                );
            }
        }
    }
    stats.unique_instances = warmed_instances.len();
    log_bypass_warmup_round(
        endpoint,
        scope,
        &stats,
        mazbri_core::num::millis_u64(started.elapsed()),
    );
    stats
}

async fn wait_for_bypass_slots(
    pool: &UpstreamHttp2ClientPool,
    endpoint: &str,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let backoff = Backoff::default();
    let mut attempt = 0u32;
    loop {
        if *shutdown_rx.borrow() {
            return false;
        }
        if !pool.all_slots_for_endpoint(endpoint).is_empty() {
            return true;
        }
        if pool.warmup_endpoint(endpoint).await.is_ok()
            && !pool.all_slots_for_endpoint(endpoint).is_empty()
        {
            return true;
        }
        let delay = backoff.delay(attempt);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return false;
                }
            }
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// 启动 bypass 全槽位预热 + 周期保活 + 路由热更新联动后台任务。
///
/// 返回用于路由热更新唤醒的 `mpsc::Sender<()>`；关闭预热时返回 `None`。
#[must_use]
pub fn spawn_bypass_channel_warmup(
    upstream_pool: UpstreamHttp2ClientPool,
    route_engine: Arc<ArcSwap<GatewayRouteEngine>>,
    bypass_endpoint: String,
    cfg: BypassWarmupConfig,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::sync::mpsc::Sender<()>> {
    if !cfg.enabled {
        tracing::info!("Bypass channel warmup disabled by configuration");
        return None;
    }

    // 注册槽位后台 refresh 换入前预热钩子（衔接 K8s HPA 新扩容 bypass Pod）。
    let hook_pool = upstream_pool.clone();
    let hook_routes = Arc::clone(&route_engine);
    let hook_endpoint = bypass_endpoint.clone();
    let hook_cfg = cfg.clone();
    upstream_pool.set_slot_refresh_warmup_hook(Arc::new(move |ep, slot| {
        let pool = hook_pool.clone();
        let routes = Arc::clone(&hook_routes);
        let expected_ep = hook_endpoint.clone();
        let cfg = hook_cfg.clone();
        Box::pin(async move {
            if ep == expected_ep {
                warm_single_slot_for_refresh(&pool, &ep, &slot, &routes, &cfg).await;
            }
        })
    }));

    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel::<()>(4);
    tokio::spawn(async move {
        if !wait_for_bypass_slots(&upstream_pool, &bypass_endpoint, &mut shutdown_rx).await {
            return;
        }

        // 启动首轮全槽位全量预热（如 bypass 仍在初始化，短暂退避直到至少 1 槽成功）。
        let backoff = Backoff::default();
        let mut init_attempt = 0u32;
        loop {
            let stats = run_bypass_warmup_round(
                &upstream_pool,
                &bypass_endpoint,
                &route_engine,
                &cfg,
                BypassWarmupScope::All,
            )
            .await;
            if stats.succeeded_slots > 0 || stats.channels == 0 {
                break;
            }
            let delay = backoff.delay(init_attempt);
            init_attempt = init_attempt.saturating_add(1);
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
                () = tokio::time::sleep(delay) => {}
            }
        }

        let interval = Duration::from_secs(cfg.interval_secs.max(5));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_reload = reload_rx.recv() => {
                    if maybe_reload.is_none() {
                        break;
                    }
                    while reload_rx.try_recv().is_ok() {}
                    let _ = run_bypass_warmup_round(
                        &upstream_pool,
                        &bypass_endpoint,
                        &route_engine,
                        &cfg,
                        BypassWarmupScope::All,
                    )
                    .await;
                }
                _ = ticker.tick() => {
                    let _ = run_bypass_warmup_round(
                        &upstream_pool,
                        &bypass_endpoint,
                        &route_engine,
                        &cfg,
                        BypassWarmupScope::KeepaliveOnly,
                    )
                    .await;
                }
            }
        }
    });

    Some(reload_tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// cbpro 的 tarpc 服务是 `CBProService`：用其它服务的 `health`
    /// 请求按 bincode 编码后，在 cbpro 侧不会被解码成 `health`，只能用 cbpro 自己的客户端探测。
    #[test]
    fn cbpro_health_probe_must_use_cbpro_protocol() {
        use mazbri_rpc::{BillingServiceRequest, CBProServiceRequest};
        let foreign = bincode::serialize(&BillingServiceRequest::Health {})
            .expect("serialize billing health");
        let decoded = bincode::deserialize::<CBProServiceRequest>(&foreign);
        assert!(!matches!(decoded, Ok(CBProServiceRequest::Health {})));

        let native =
            bincode::serialize(&CBProServiceRequest::Health {}).expect("serialize cbpro health");
        let decoded = bincode::deserialize::<CBProServiceRequest>(&native);
        assert!(matches!(decoded, Ok(CBProServiceRequest::Health {})));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let b = Backoff::default();
        let secs: Vec<f64> = (0..8).map(|i| b.delay(i).as_secs_f64()).collect();
        assert_eq!(secs, vec![0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0]);
        assert_eq!(b.delay(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn dns_and_connect_failures_are_transient() {
        let dns = mazbri_tls::TlsError::Resolve("Failed to resolve 'mazbri-ratelimit:8888'".into());
        assert!(is_transient(&dns.into_core()));
        assert!(is_transient(&CoreError::Tls(
            "TCP connect failed: Connection refused".into()
        )));
        assert!(is_transient(&CoreError::Io(std::io::Error::from(
            ErrorKind::ConnectionRefused
        ))));
        assert!(!is_transient(&CoreError::Config("missing port".into())));
        assert!(!is_transient(&CoreError::Tls(
            "invalid peer certificate".into()
        )));
    }

    fn fast() -> Backoff {
        Backoff {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(2),
            warn_after: 1,
        }
    }

    #[tokio::test]
    async fn retries_until_success() {
        let calls = Arc::new(AtomicU32::new(0));
        let ok = warmup_until_ready("svc", "x:1", fast(), || {
            let calls = Arc::clone(&calls);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) < 4 {
                    Err(CoreError::Network("not yet".into()))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(ok);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn gives_up_on_non_transient() {
        let calls = Arc::new(AtomicU32::new(0));
        let ok = warmup_until_ready("svc", "x:1", fast(), || {
            let calls = Arc::clone(&calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(CoreError::Config("bad".into()))
            }
        })
        .await;
        assert!(!ok);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
