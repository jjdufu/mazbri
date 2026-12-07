use super::engine::LocalRateLimitEngine;
use super::snapshot::TenantPolicySnapshot;
use super::usage_buffer::UsageDeltaRecord;
use crate::config::ServiceEndpoint;
use crate::tarpc_client::TarpcClientPool;
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::ratelimit::{
    AckControlCommandsRequest, ControlCommand, GetControlCommandsRequest,
    GetPolicySnapshotsRequest, IngestUsageDeltasRequest,
};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

const RATELIMIT_PAGE_SIZE: i32 = 1000;
const RATELIMIT_MAX_PAGES: usize = 1000;

pub async fn refresh_snapshots_once(
    engine: Arc<LocalRateLimitEngine>,
    tarpc_pool: &TarpcClientPool,
    ratelimit_endpoint: &ServiceEndpoint,
) -> Result<(), String> {
    let client = tarpc_pool
        .get_ratelimit_client(ratelimit_endpoint.url())
        .await
        .map_err(|err| err.to_string())?;
    let mut cursor_updated_at_unix: Option<i64> = None;
    let mut cursor_id: Option<String> = None;
    let mut raw_snapshots = Vec::new();
    let page_limit = usize::saturating_from(RATELIMIT_PAGE_SIZE);

    for page_idx in 0..RATELIMIT_MAX_PAGES {
        let request = GetPolicySnapshotsRequest {
            tenant_id: None,
            min_version: 0,
            include_disabled: true,
            page_size: RATELIMIT_PAGE_SIZE,
            cursor_updated_at_unix,
            cursor_id: cursor_id.clone(),
        };
        let response = match client
            .get_policy_snapshots(
                TarpcClientPool::rpc_context(ratelimit_endpoint.timeout()),
                request,
            )
            .await
        {
            Ok(res) => res,
            Err(err) => {
                tarpc_pool.remove_client(ratelimit_endpoint.url());
                return Err(err.to_string());
            }
        };
        if let Some(err) = response.error.as_ref() {
            return Err(err.message());
        }
        let page_len = response.snapshots.len();
        if let Some(last) = response.snapshots.last() {
            cursor_updated_at_unix = Some(last.updated_at_unix);
            cursor_id = Some(last.id.clone());
        }
        raw_snapshots.extend(response.snapshots);
        if page_len < page_limit {
            break;
        }
        if page_idx + 1 == RATELIMIT_MAX_PAGES {
            warn!(
                fetched = raw_snapshots.len(),
                "Rate limit policy snapshot pagination reached safety page cap"
            );
        }
    }

    // Authoritative empty set clears stale cached policies.
    if raw_snapshots.is_empty() {
        engine.replace_snapshots(Vec::new());
        return Ok(());
    }

    let mut decoded = Vec::with_capacity(raw_snapshots.len());
    for raw in raw_snapshots {
        let raw_id = raw.id.clone();
        let raw_tenant_id = raw.tenant_id.clone();
        if let Some(snapshot) = TenantPolicySnapshot::from_rpc(raw) {
            decoded.push(snapshot);
        } else {
            error!(
                snapshot_id = %raw_id,
                tenant_id = %raw_tenant_id,
                "Failed to decode rate limit policy snapshot; retaining previous snapshot set"
            );
            return Err(format!(
                "invalid rate limit policy snapshot (id={raw_id}, tenant_id={raw_tenant_id})"
            ));
        }
    }
    engine.replace_snapshots(decoded);
    Ok(())
}

pub fn spawn_snapshot_refresher(
    engine: Arc<LocalRateLimitEngine>,
    tarpc_pool: TarpcClientPool,
    ratelimit_endpoint: ServiceEndpoint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            match refresh_snapshots_once(Arc::clone(&engine), &tarpc_pool, &ratelimit_endpoint)
                .await
            {
                Ok(()) => {
                    super::metrics::LOCAL_RATELIMIT_REFRESH_TOTAL
                        .with_label_values(&["success"])
                        .inc();
                }
                Err(error) => {
                    super::metrics::LOCAL_RATELIMIT_REFRESH_TOTAL
                        .with_label_values(&["error"])
                        .inc();
                    engine.update_snapshot_age_metric();
                    warn!(error = % error, "Gateway ratelimit snapshot refresh failed");
                }
            }
        }
    })
}

pub fn spawn_usage_flusher(
    engine: Arc<LocalRateLimitEngine>,
    tarpc_pool: TarpcClientPool,
    ratelimit_endpoint: ServiceEndpoint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let drained = engine.flush_usage_buffer();
            if drained.is_empty() {
                continue;
            }
            let deltas = drained
                .into_iter()
                .map(|UsageDeltaRecord { delta }| delta)
                .collect::<Vec<_>>();
            let client = match tarpc_pool
                .get_ratelimit_client(ratelimit_endpoint.url())
                .await
            {
                Ok(client) => client,
                Err(error) => {
                    warn!(error = % error, "Gateway ratelimit usage flush client acquisition failed");
                    super::metrics::LOCAL_RATELIMIT_USAGE_FLUSH_TOTAL
                        .with_label_values(&["error"])
                        .inc();
                    for delta in deltas {
                        engine.usage_buffer().record(delta);
                    }
                    continue;
                }
            };
            let request = IngestUsageDeltasRequest {
                deltas: deltas.clone(),
            };
            match client
                .ingest_usage_deltas(
                    TarpcClientPool::rpc_context(ratelimit_endpoint.timeout()),
                    request,
                )
                .await
            {
                Ok(response) if response.success => {
                    LocalRateLimitEngine::apply_usage_flush_result(usize::saturating_from(
                        response.ingested.max(0),
                    ));
                }
                Ok(response) => {
                    super::metrics::LOCAL_RATELIMIT_USAGE_FLUSH_TOTAL
                        .with_label_values(&["error"])
                        .inc();
                    warn!(
                        error = ? response.error,
                        ingested = response.ingested,
                        "Gateway ratelimit usage flush rejected; re-queuing deltas"
                    );
                    for delta in deltas {
                        engine.usage_buffer().record(delta);
                    }
                }
                Err(error) => {
                    super::metrics::LOCAL_RATELIMIT_USAGE_FLUSH_TOTAL
                        .with_label_values(&["error"])
                        .inc();
                    warn!(error = % error, "Gateway ratelimit usage flush failed");
                    tarpc_pool.remove_client(ratelimit_endpoint.url());
                    for delta in deltas {
                        engine.usage_buffer().record(delta);
                    }
                }
            }
        }
    })
}

async fn poll_control_commands_once(
    engine: &Arc<LocalRateLimitEngine>,
    tarpc_pool: &TarpcClientPool,
    ratelimit_endpoint: &ServiceEndpoint,
) {
    let client = match tarpc_pool
        .get_ratelimit_client(ratelimit_endpoint.url())
        .await
    {
        Ok(client) => client,
        Err(err) => {
            warn!(error = %err, "Gateway ratelimit command poll client acquisition failed");
            return;
        }
    };
    let mut cursor_updated_at_unix: Option<i64> = None;
    let mut cursor_id: Option<String> = None;
    let mut all_commands: Vec<ControlCommand> = Vec::new();
    let page_limit = usize::saturating_from(RATELIMIT_PAGE_SIZE);

    for page_idx in 0..RATELIMIT_MAX_PAGES {
        match client
            .get_control_commands(
                TarpcClientPool::rpc_context(ratelimit_endpoint.timeout()),
                GetControlCommandsRequest {
                    tenant_id: None,
                    page_size: RATELIMIT_PAGE_SIZE,
                    cursor_updated_at_unix,
                    cursor_id: cursor_id.clone(),
                },
            )
            .await
        {
            Ok(response) => {
                if let Some(err) = response.error.as_ref() {
                    warn!(error = %err.message(), "Gateway ratelimit command poll rejected");
                    return;
                }
                let page_len = response.commands.len();
                if let Some(last) = response.commands.last() {
                    cursor_updated_at_unix = Some(last.created_at_unix);
                    cursor_id = Some(last.id.clone());
                }
                all_commands.extend(response.commands);
                if page_len < page_limit {
                    break;
                }
                if page_idx + 1 == RATELIMIT_MAX_PAGES {
                    warn!(
                        fetched = all_commands.len(),
                        "Rate limit control command pagination reached safety page cap"
                    );
                }
            }
            Err(err) => {
                warn!(error = %err, "Gateway ratelimit command poll failed");
                tarpc_pool.remove_client(ratelimit_endpoint.url());
                return;
            }
        }
    }

    engine.update_control_commands(&all_commands);
    let command_ids = all_commands
        .iter()
        .map(|command| command.id.clone())
        .collect::<Vec<_>>();

    if engine.take_policy_refresh_request() {
        match refresh_snapshots_once(Arc::clone(engine), tarpc_pool, ratelimit_endpoint).await {
            Ok(()) => {
                super::metrics::LOCAL_RATELIMIT_REFRESH_TOTAL
                    .with_label_values(&["success"])
                    .inc();
                info!("Gateway ratelimit policy refresh triggered by control command");
            }
            Err(err) => {
                super::metrics::LOCAL_RATELIMIT_REFRESH_TOTAL
                    .with_label_values(&["error"])
                    .inc();
                warn!(
                    error = %err,
                    "Gateway ratelimit policy refresh (control command) failed"
                );
            }
        }
    }

    if !command_ids.is_empty() {
        let _ = client
            .ack_control_commands(
                TarpcClientPool::rpc_context(ratelimit_endpoint.timeout()),
                AckControlCommandsRequest {
                    gateway_id: engine.gateway_id().to_string(),
                    command_ids,
                },
            )
            .await;
    }
}

pub fn spawn_command_poller(
    engine: Arc<LocalRateLimitEngine>,
    tarpc_pool: TarpcClientPool,
    ratelimit_endpoint: ServiceEndpoint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;
            poll_control_commands_once(&engine, &tarpc_pool, &ratelimit_endpoint).await;
        }
    })
}

pub fn spawn_bucket_janitor(engine: Arc<LocalRateLimitEngine>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            engine.update_snapshot_age_metric();
            let removed = engine.prune_buckets();
            if removed > 0 {
                info!(removed, "Removed stale local ratelimit buckets");
            }
        }
    })
}
