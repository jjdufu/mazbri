use crate::http_config_client::HttpConfigClient;
use crate::registry::connection::ConnectionManager;
use crate::registry::pipeline::ConfigPipeline;
use crate::registry::types::{ConfigPush, ServiceMetadata};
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

async fn apply_heartbeat_config_change(
    client: &HttpConfigClient,
    metadata: &parking_lot::RwLock<ServiceMetadata>,
    pipeline: &ConfigPipeline,
    pipeline_mutex: &Mutex<()>,
    latest_version: i32,
) -> Option<i32> {
    info!(
        server_version = latest_version,
        "心跳检测到配置变更，触发管线处理"
    );
    let service_name = metadata.read().service_name.clone();
    let _guard = pipeline_mutex.lock().await;
    let config_resp = match client.fetch_config().await {
        Ok(config_resp) => config_resp,
        Err(e) => {
            warn!(
                error = %e,
                "心跳触发的配置获取失败，中止本次更新并保留当前生效配置"
            );
            return None;
        }
    };
    let version = if config_resp.version > 0 {
        config_resp.version
    } else {
        latest_version
    };
    let push = ConfigPush {
        service_name,
        version,
        content: config_resp.content,
        content_hash: config_resp.content_hash,
        pushed_by: "heartbeat".to_string(),
    };
    match pipeline.process_config_change(&push).await {
        Ok(res) if res.applied => {
            client
                .update_cached_config(push.content_hash, version)
                .await;
            metadata.write().config_version = version;
        }
        Ok(res) => {
            warn!(
                accepted = res.accepted,
                message = ?res.message,
                "心跳触发的配置未通过管线应用，保留当前配置版本"
            );
        }
        Err(e) => {
            warn!(error = %e, "心跳触发的管线处理失败");
        }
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
            connection_manager.on_ws_connected().await;
            info!(
                node_id = %reg.id,
                config_version = reg.config_version,
                "节点自动重注册成功"
            );
        }
        Err(e) => {
            connection_manager.on_disconnect().await;
            warn!(error = %e, "节点自动重注册失败");
        }
    }
}

pub(crate) fn spawn_heartbeat_task(
    token: tokio_util::sync::CancellationToken,
    client: Arc<HttpConfigClient>,
    metadata: Arc<parking_lot::RwLock<ServiceMetadata>>,
    pipeline: Arc<ConfigPipeline>,
    pipeline_mutex: Arc<Mutex<()>>,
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
                            connection_manager.on_ws_connected().await;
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
                                if let Some(checked_version) = apply_heartbeat_config_change(
                                    &client,
                                    &metadata,
                                    &pipeline,
                                    &pipeline_mutex,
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
                            connection_manager.on_disconnect().await;
                            warn!(error = %resp.error_message, "心跳失败");
                            if is_not_registered_error(&resp.error_message) {
                                attempt_reregister(&client, &metadata, &connection_manager).await;
                            }
                        }
                        Err(e) => {
                            connection_manager.on_disconnect().await;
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
