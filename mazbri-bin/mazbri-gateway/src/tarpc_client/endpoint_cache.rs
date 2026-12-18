use super::PooledClient;
use dashmap::{DashMap, DashSet};
use mazbri_core::metrics::{RpcMetricsChannel, spawn_rpc_client};
use mazbri_core::{CoreError, ServiceName};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tarpc::RequestName;
use tarpc::client;
use tracing::{debug, info};

const CALLER: &str = ServiceName::Gateway.as_str();
const CONNECT_FAILURE_BACKOFF: Duration = Duration::from_secs(1);

/// 统一的 mTLS `tarpc` 端点客户端缓存：
/// - 封装 TTL 轮换与 2×TTL 宽限清理；
/// - 封装按端点分片的单飞 `connect_lock`；
/// - 封装 1s 建连失败退避与非阻塞后台单飞建连；
/// - 封装基于 `created_at` 的精确条件驱逐（避免并发报错误删新建健康连接）。
pub struct TarpcEndpointCache<C, Req, Resp> {
    service_label: &'static str,
    callee: &'static str,
    clients: Arc<DashMap<String, PooledClient<C>>>,
    connect_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    retry_after: Arc<DashMap<String, Instant>>,
    bg_connecting: Arc<DashSet<String>>,
    tls_connector: mazbri_tls::TlsConnector,
    client_ttl: Duration,
    _marker: PhantomData<fn() -> (Req, Resp)>,
}

impl<C, Req, Resp> Clone for TarpcEndpointCache<C, Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            service_label: self.service_label,
            callee: self.callee,
            clients: Arc::clone(&self.clients),
            connect_locks: Arc::clone(&self.connect_locks),
            retry_after: Arc::clone(&self.retry_after),
            bg_connecting: Arc::clone(&self.bg_connecting),
            tls_connector: self.tls_connector.clone(),
            client_ttl: self.client_ttl,
            _marker: PhantomData,
        }
    }
}

impl<C, Req, Resp> TarpcEndpointCache<C, Req, Resp>
where
    C: From<RpcMetricsChannel<Req, Resp>> + Clone + Send + Sync + 'static,
    Req: RequestName + Serialize + Send + Sync + 'static,
    Resp: DeserializeOwned + Send + 'static,
{
    #[must_use]
    pub fn new(
        service_label: &'static str,
        callee: &'static str,
        tls_connector: mazbri_tls::TlsConnector,
        client_ttl: Duration,
    ) -> Self {
        Self {
            service_label,
            callee,
            clients: Arc::new(DashMap::new()),
            connect_locks: Arc::new(DashMap::new()),
            retry_after: Arc::new(DashMap::new()),
            bg_connecting: Arc::new(DashSet::new()),
            tls_connector,
            client_ttl: client_ttl.max(Duration::from_secs(1)),
            _marker: PhantomData,
        }
    }

    fn is_expired(&self, created_at: Instant) -> bool {
        created_at.elapsed() >= self.client_ttl
    }

    fn is_expired_grace(&self, created_at: Instant) -> bool {
        created_at.elapsed() >= self.client_ttl.saturating_mul(2)
    }

    fn is_in_backoff(&self, addr: &str) -> bool {
        let now = Instant::now();
        self.retry_after.get(addr).is_some_and(|until| now < *until)
    }

    pub fn record_backoff(&self, addr: &str) {
        self.retry_after
            .insert(addr.to_string(), Instant::now() + CONNECT_FAILURE_BACKOFF);
    }

    /// 获取或单飞新建指定端点的 mTLS `tarpc` 客户端，返回 `(client, created_at)`。
    ///
    /// # Errors
    ///
    /// 处于建连失败退避窗、DNS/地址解析失败或 mTLS 握手失败时返回错误。
    pub async fn get_with_created_at(&self, addr: &str) -> Result<(C, Instant), CoreError> {
        if let Some(entry) = self.clients.get(addr)
            && !self.is_expired(entry.created_at)
        {
            return Ok((entry.client.clone(), entry.created_at));
        }
        if self.is_in_backoff(addr) {
            return Err(CoreError::Network(format!(
                "{} client in short reconnect backoff",
                self.service_label
            )));
        }

        let connect_gate = Arc::clone(
            self.connect_locks
                .entry(addr.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .value(),
        );
        let result = {
            let _guard = connect_gate.lock().await;
            if let Some(entry) = self.clients.get(addr)
                && !self.is_expired(entry.created_at)
            {
                Ok((entry.client.clone(), entry.created_at))
            } else if self.is_in_backoff(addr) {
                Err(CoreError::Network(format!(
                    "{} client in short reconnect backoff",
                    self.service_label
                )))
            } else {
                info!(
                    addr = %addr,
                    service = self.service_label,
                    "Creating new tarpc client (mTLS)"
                );
                let connect_res = self.connect_fresh(addr).await;
                match connect_res {
                    Ok((target, client)) => {
                        self.retry_after.remove(addr);
                        let pooled = PooledClient::new(client.clone());
                        let created_at = pooled.created_at;
                        self.clients.insert(addr.to_string(), pooled);
                        info!(
                            addr = %addr,
                            service = self.service_label,
                            server_name = ?target.server_name,
                            "tarpc client connected (mTLS)"
                        );
                        Ok((client, created_at))
                    }
                    Err(err) => {
                        self.record_backoff(addr);
                        Err(err)
                    }
                }
            }
        };
        self.connect_locks
            .remove_if(addr, |_, gate| Arc::strong_count(gate) <= 2);
        result
    }

    async fn connect_fresh(&self, addr: &str) -> Result<(mazbri_tls::ConnectTarget, C), CoreError> {
        let target = mazbri_tls::resolve_connect_target(addr)
            .await
            .map_err(mazbri_tls::TlsError::into_core)?;
        let transport = mazbri_tls::tls_connect_with_server_name(
            target.socket_addr,
            self.tls_connector.clone(),
            target.server_name.as_deref(),
            tarpc::tokio_serde::formats::Bincode::default(),
        )
        .await
        .map_err(|err| CoreError::Tls(err.to_string()))?;
        let client: C = spawn_rpc_client(client::Config::default(), transport, CALLER, self.callee);
        Ok((target, client))
    }

    /// 获取或单飞新建客户端。
    ///
    /// # Errors
    ///
    /// 建连或退避失败时返回错误。
    pub async fn get(&self, addr: &str) -> Result<C, CoreError> {
        self.get_with_created_at(addr)
            .await
            .map(|(client, _)| client)
    }

    /// 非阻塞快路径：命中未过期缓存立即返回；否则在单飞与 1s 失败退避约束下异步建连并返回 `None`。
    #[must_use]
    pub fn try_get_ready(&self, addr: &str) -> Option<C> {
        if let Some(entry) = self.clients.get(addr)
            && !self.is_expired(entry.created_at)
        {
            return Some(entry.client.clone());
        }
        if self.is_in_backoff(addr) {
            return None;
        }
        if !self.bg_connecting.insert(addr.to_string()) {
            return None;
        }
        let cache = self.clone();
        let endpoint = addr.to_string();
        tokio::spawn(async move {
            struct ConnectingGuard {
                set: Arc<DashSet<String>>,
                endpoint: String,
            }
            impl Drop for ConnectingGuard {
                fn drop(&mut self) {
                    self.set.remove(&self.endpoint);
                }
            }
            let _guard = ConnectingGuard {
                set: Arc::clone(&cache.bg_connecting),
                endpoint: endpoint.clone(),
            };
            let _ = cache.get_with_created_at(&endpoint).await;
        });
        None
    }

    /// 仅当当前缓存条目 `created_at` 精确匹配时才驱逐，防止并发失败误删新建健康连接。
    pub fn evict_if_created_at(&self, addr: &str, created_at: Instant) -> bool {
        let removed = self
            .clients
            .remove_if(addr, |_, entry| entry.created_at == created_at)
            .is_some();
        if removed {
            debug!(
                addr = %addr,
                service = self.service_label,
                "Evicted tarpc client matching created_at"
            );
        }
        removed
    }

    pub fn remove_matching(&self, addr: &str) {
        let pooled_prefix = format!("{addr}|");
        let keys = self
            .clients
            .iter()
            .filter_map(|entry| {
                if entry.key() == addr || entry.key().starts_with(&pooled_prefix) {
                    Some(entry.key().clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for key in keys {
            self.clients.remove(&key);
        }
    }

    pub fn cleanup_stale(&self) -> usize {
        let expired_keys = self
            .clients
            .iter()
            .filter(|entry| self.is_expired_grace(entry.created_at))
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>();
        let count = expired_keys.len();
        for key in expired_keys {
            self.clients.remove(&key);
        }
        let now = Instant::now();
        self.retry_after.retain(|_, until| now < *until);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_eviction_preserves_newer_reconnected_client() {
        let cache: DashMap<String, PooledClient<u64>> = DashMap::new();
        let addr = "mazbri-auth:8888";
        let old_created_at = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(Instant::now);
        let new_created_at = Instant::now();

        cache.insert(
            addr.to_string(),
            PooledClient {
                client: 1,
                created_at: old_created_at,
            },
        );
        cache.insert(
            addr.to_string(),
            PooledClient {
                client: 2,
                created_at: new_created_at,
            },
        );

        let removed_old = cache
            .remove_if(addr, |_, entry| entry.created_at == old_created_at)
            .is_some();
        assert!(!removed_old);
        assert_eq!(cache.get(addr).expect("new client kept").client, 2);

        let removed_new = cache
            .remove_if(addr, |_, entry| entry.created_at == new_created_at)
            .is_some();
        assert!(removed_new);
        assert!(cache.get(addr).is_none());
    }
}
