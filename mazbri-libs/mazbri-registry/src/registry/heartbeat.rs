use crate::http_config_client::HttpConfigClient;
use crate::registry::connection::ConnectionManager;
use crate::registry::registry_impl::ConfigValidator;
use crate::registry::types::ServiceMetadata;
use mazbri_tls::{CertClient, ManagedCertHandle};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

pub(crate) struct RevocationSyncTarget {
    pub cert_handle: ManagedCertHandle,
    pub cert_client: Arc<CertClient>,
}

fn is_not_registered_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("not registered") || message.contains("未注册")
}

async fn check_heartbeat_config_change(
    client: &HttpConfigClient,
    metadata: &parking_lot::RwLock<ServiceMetadata>,
    config_validator: Option<&ConfigValidator>,
    check_mutex: &Mutex<()>,
    latest_version: i32,
) -> Option<i32> {
    let service_name = metadata.read().service_name.clone();
    info!(
        service = %service_name,
        server_version = latest_version,
        "心跳检测到配置变更，拉取最新配置进行校验"
    );
    let _guard = check_mutex.lock().await;
    let config_resp = match client.fetch_config().await {
        Ok(config_resp) => config_resp,
        Err(e) => {
            warn!(
                service = %service_name,
                error = %e,
                "心跳触发的配置获取失败，保留当前生效配置"
            );
            return None;
        }
    };
    let version = if config_resp.version > 0 {
        config_resp.version
    } else {
        latest_version
    };
    if let Some(validator) = config_validator {
        if let Err(e) = validator(&config_resp.content) {
            warn!(
                service = %service_name,
                version,
                error = %e,
                "心跳拉取的新配置未通过 TOML 校验，保留当前生效配置"
            );
        } else {
            info!(
                service = %service_name,
                version,
                "配置已变更并通过校验，需重启服务生效"
            );
        }
    } else {
        info!(
            service = %service_name,
            version,
            content_length = config_resp.content.len(),
            "收到配置变更通知，需重启服务生效"
        );
    }
    Some(version)
}

async fn attempt_reregister(
    client: &HttpConfigClient,
    metadata: &parking_lot::RwLock<ServiceMetadata>,
    connection_manager: &ConnectionManager,
) {
    let (reg_ip, reg_port, health_url, started_at) = {
        let m = metadata.read();
        (
            m.ip.clone(),
            m.port,
            m.health_check_url.clone(),
            m.started_at,
        )
    };
    match client
        .register_node(reg_ip, reg_port, health_url, started_at)
        .await
    {
        Ok(reg) => {
            connection_manager.mark_connected();
            info!(
                node_id = %reg.id,
                config_version = reg.config_version,
                "节点自动重注册成功"
            );
        }
        Err(e) => {
            connection_manager.mark_disconnected();
            warn!(error = %e, "节点自动重注册失败");
        }
    }
}

pub(crate) fn spawn_heartbeat_task(
    token: tokio_util::sync::CancellationToken,
    client: Arc<HttpConfigClient>,
    metadata: Arc<parking_lot::RwLock<ServiceMetadata>>,
    config_validator: Option<ConfigValidator>,
    check_mutex: Arc<Mutex<()>>,
    connection_manager: Arc<ConnectionManager>,
    revocation_sync: Option<Arc<RevocationSyncTarget>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(client.heartbeat_interval());
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_checked_remote_version: i32 = 0;
        loop {
            tokio::select! {
                () = token.cancelled() => {
                    info!("心跳任务收到关闭信号");
                    break;
                }
                _ = interval.tick() => {
                    let (ip, port) = {
                        let m = metadata.read();
                        (m.ip.clone(), m.port)
                    };
                    match client.send_heartbeat(&ip, port).await {
                        Ok(resp) if resp.success => {
                            connection_manager.mark_connected();
                            if let Some(ref sync_target) = revocation_sync
                                && !resp.revoked_serials_digest.is_empty()
                                && let Err(e) = sync_target
                                    .cert_handle
                                    .sync_revoked_serials_if_digest_changed(
                                        &sync_target.cert_client,
                                        &resp.revoked_serials_digest,
                                    )
                                    .await
                            {
                                warn!(
                                    error = %e,
                                    "心跳触发的已吊销证书序列号同步失败"
                                );
                            }
                            if resp.config_changed && resp.latest_version > last_checked_remote_version {
                                if let Some(checked_version) = check_heartbeat_config_change(
                                    &client,
                                    &metadata,
                                    config_validator.as_ref(),
                                    &check_mutex,
                                    resp.latest_version,
                                )
                                .await
                                {
                                    last_checked_remote_version = last_checked_remote_version
                                        .max(checked_version)
                                        .max(resp.latest_version);
                                }
                            } else {
                                debug!("心跳已发送");
                            }
                        }
                        Ok(resp) => {
                            connection_manager.mark_disconnected();
                            warn!(error = %resp.error_message, "心跳失败");
                            if is_not_registered_error(&resp.error_message) {
                                attempt_reregister(&client, &metadata, &connection_manager).await;
                            }
                        }
                        Err(e) => {
                            connection_manager.mark_disconnected();
                            warn!(error = %e, "心跳请求失败");
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::is_not_registered_error;

    #[test]
    fn detects_not_registered_messages() {
        assert!(is_not_registered_error("Node is not registered"));
        assert!(is_not_registered_error("节点未注册"));
        assert!(!is_not_registered_error("database timeout"));
    }
}
