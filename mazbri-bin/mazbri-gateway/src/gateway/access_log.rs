//! Async bounded access-log snapshot queue for `mazbri-gateway` (`gateway.access`).
//!
//! Covers completed, rejected, and idempotency-replayed gateway requests:
//! - Captures lightweight `Arc<str>` / `Cow<'static, str>` snapshots on the request path.
//! - Serializes and emits via a bounded (`16,384`) background Tokio worker.
//! - Falls back to synchronous in-place emission on `Full` or `Closed` so L3 billing
//!   reconciliation never loses an access log line.

use mazbri_core::{
    AccessBillingFields, AccessHttpFields, AccessLogEvent, AccessNetworkFields,
    AccessOutcomeFields, AccessPayloadFields, AccessRouteFields, AccessTimingFields,
    AccessUpstreamMetaFields, OutcomeClass, TraceContext, emit_access_log, normalize_upstream_host,
};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};

const ACCESS_LOG_QUEUE_CAPACITY: usize = 16_384;
static PENDING_GATEWAY_LOGS: AtomicUsize = AtomicUsize::new(0);
static LOG_DRAIN_NOTIFY: Notify = Notify::const_new();

#[derive(Debug, Clone)]
pub enum SnapshotStr {
    Static(&'static str),
    Shared(Arc<str>),
}

impl SnapshotStr {
    fn into_cow(self) -> Cow<'static, str> {
        match self {
            Self::Static(s) => Cow::Borrowed(s),
            Self::Shared(arc) => Cow::Owned(arc.to_string()),
        }
    }
}

pub struct GatewayAccessLogSnapshot {
    pub message: &'static str,
    pub service: Cow<'static, str>,
    pub trace_context: TraceContext,
    pub tenant_id: Option<Arc<str>>,
    pub tenant_code: Option<Arc<str>>,
    pub product_id: Option<Arc<str>>,
    pub supplier_id: Option<Arc<str>>,
    pub supplier_code: Option<Arc<str>>,
    pub channel_id: Option<Arc<str>>,
    pub channel_code: Option<Arc<str>>,
    pub attempt_order: Option<u32>,
    pub api_key_id: Option<Arc<str>>,
    pub method: String,
    pub host_header: Option<String>,
    pub path: String,
    pub route_template: Option<Arc<str>>,
    pub status_code: u16,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub user_agent: Option<String>,
    pub timing: AccessTimingFields,
    pub billing: AccessBillingFields,
    pub upstream_url: Option<Arc<str>>,
    pub live_upstream: bool,
    pub upstream_status_code: Option<u16>,
    pub client_ip: String,
    pub xff: Option<String>,
    pub cache_hit: bool,
    pub fallback_used: bool,
    pub retry_reasons: Vec<String>,
    pub upstream_request_id: Option<String>,
    pub upstream_mode: SnapshotStr,
    pub contract_id: SnapshotStr,
    pub error_code: String,
    pub error_stage: Cow<'static, str>,
    pub outcome: OutcomeClass,
    pub error_class: &'static str,
    pub payload: AccessPayloadFields,
}

impl GatewayAccessLogSnapshot {
    pub fn emit(self) {
        let upstream_host = self
            .upstream_url
            .as_deref()
            .filter(|_| self.live_upstream)
            .and_then(normalize_upstream_host);
        let route_template = self
            .route_template
            .as_deref()
            .map_or_else(|| self.path.clone(), str::to_owned);
        let event = AccessLogEvent::builder(self.service)
            .message(self.message)
            .trace_context(&self.trace_context)
            .route(AccessRouteFields {
                tenant_id: self.tenant_id,
                tenant_code: self.tenant_code,
                product_id: self.product_id,
                supplier_id: self.supplier_id,
                supplier_code: self.supplier_code,
                channel_id: self.channel_id,
                channel_code: self.channel_code,
                attempt_order: self.attempt_order,
                api_key_id: self.api_key_id,
            })
            .http(AccessHttpFields {
                method: self.method,
                protocol: Cow::Borrowed("HTTP/2"),
                host_header: self.host_header,
                path: self.path,
                route_template,
                status_code: self.status_code,
                request_bytes: self.request_bytes,
                response_bytes: self.response_bytes,
                user_agent: self.user_agent,
            })
            .timing(self.timing)
            .billing(self.billing)
            .network(AccessNetworkFields {
                upstream_host,
                upstream_status_code: self.upstream_status_code,
                client_ip: Some(self.client_ip),
                xff: self.xff,
                cache_hit: self.cache_hit,
                fallback_used: self.fallback_used,
                retry_reasons: self.retry_reasons,
                upstream_request_id: self.upstream_request_id,
            })
            .upstream_meta(AccessUpstreamMetaFields {
                upstream_mode: self.upstream_mode.into_cow(),
                contract_id: self.contract_id.into_cow(),
            })
            .outcome(AccessOutcomeFields {
                error_code: self.error_code,
                error_stage: self.error_stage,
                response_flags: Cow::Borrowed(self.outcome.response_flags),
                error_source: Cow::Borrowed(self.outcome.error_source.as_str()),
                error_class: Cow::Borrowed(self.error_class),
            })
            .payload(self.payload)
            .build();
        emit_access_log("gateway.access", &event);
    }
}

#[derive(Clone)]
pub struct GatewayLogSender {
    tx: mpsc::Sender<GatewayAccessLogSnapshot>,
    track_global_pending: bool,
}

#[cfg(test)]
#[must_use]
pub(crate) fn test_capture_channel(
    capacity: usize,
) -> (GatewayLogSender, mpsc::Receiver<GatewayAccessLogSnapshot>) {
    let (tx, rx) = mpsc::channel(capacity.max(1));
    (
        GatewayLogSender {
            tx,
            track_global_pending: false,
        },
        rx,
    )
}

#[must_use]
pub fn spawn_gateway_log_worker() -> Option<GatewayLogSender> {
    spawn_gateway_log_worker_with_capacity(ACCESS_LOG_QUEUE_CAPACITY)
}

fn spawn_gateway_log_worker_with_capacity(capacity: usize) -> Option<GatewayLogSender> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let (tx, mut rx) = mpsc::channel::<GatewayAccessLogSnapshot>(capacity.max(1));
    handle.spawn(async move {
        while let Some(snapshot) = rx.recv().await {
            snapshot.emit();
            if PENDING_GATEWAY_LOGS.fetch_sub(1, Ordering::AcqRel) == 1 {
                LOG_DRAIN_NOTIFY.notify_waiters();
            }
        }
    });
    Some(GatewayLogSender {
        tx,
        track_global_pending: true,
    })
}

pub fn enqueue_gateway_log_snapshot(
    sender: Option<&GatewayLogSender>,
    snapshot: GatewayAccessLogSnapshot,
) {
    let Some(sender) = sender else {
        snapshot.emit();
        return;
    };
    if sender.track_global_pending {
        PENDING_GATEWAY_LOGS.fetch_add(1, Ordering::AcqRel);
    }
    if let Err(err) = sender.tx.try_send(snapshot) {
        let snapshot = match err {
            mpsc::error::TrySendError::Full(s) | mpsc::error::TrySendError::Closed(s) => s,
        };
        if sender.track_global_pending && PENDING_GATEWAY_LOGS.fetch_sub(1, Ordering::AcqRel) == 1 {
            LOG_DRAIN_NOTIFY.notify_waiters();
        }
        snapshot.emit();
    }
}

pub async fn drain_pending_logs(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let notified = LOG_DRAIN_NOTIFY.notified();
        if PENDING_GATEWAY_LOGS.load(Ordering::Acquire) == 0 {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let _ = tokio::time::timeout(deadline.saturating_duration_since(now), notified).await;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(
            remaining,
            tokio::task::spawn_blocking(mazbri_core::flush_access_logs),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> GatewayAccessLogSnapshot {
        GatewayAccessLogSnapshot {
            message: "request_completed",
            service: Cow::Borrowed("mazbri-gateway"),
            trace_context: TraceContext::current(),
            tenant_id: Some(Arc::from("tenant-1")),
            tenant_code: Some(Arc::from("T1")),
            product_id: Some(Arc::from("8000000001")),
            supplier_id: None,
            supplier_code: None,
            channel_id: None,
            channel_code: None,
            attempt_order: None,
            api_key_id: None,
            method: "POST".to_string(),
            host_header: None,
            path: "/v1/op".to_string(),
            route_template: None,
            status_code: 200,
            request_bytes: 64,
            response_bytes: 128,
            user_agent: None,
            timing: AccessTimingFields::default(),
            billing: AccessBillingFields::default(),
            upstream_url: Some(Arc::from("https://192.168.50.254:18780/v1")),
            live_upstream: true,
            upstream_status_code: Some(200),
            client_ip: "127.0.0.1".to_string(),
            xff: None,
            cache_hit: false,
            fallback_used: false,
            retry_reasons: Vec::new(),
            upstream_request_id: None,
            upstream_mode: SnapshotStr::Static("http_json"),
            contract_id: SnapshotStr::Static("BYPASS-HTTP-PROXY"),
            error_code: String::new(),
            error_stage: Cow::Borrowed(""),
            outcome: OutcomeClass::OK,
            error_class: "ok",
            payload: AccessPayloadFields::default(),
        }
    }

    #[tokio::test]
    async fn worker_drains_queued_logs_and_closed_channel_falls_back_in_place() {
        let tx = spawn_gateway_log_worker_with_capacity(2).expect("worker");
        for _ in 0..5 {
            enqueue_gateway_log_snapshot(Some(&tx), sample_snapshot());
        }
        drain_pending_logs(Duration::from_secs(1)).await;
        assert_eq!(PENDING_GATEWAY_LOGS.load(Ordering::Acquire), 0);

        let (closed_tx, rx) = mpsc::channel(1);
        drop(rx);
        let closed_sender = GatewayLogSender {
            tx: closed_tx,
            track_global_pending: true,
        };
        enqueue_gateway_log_snapshot(Some(&closed_sender), sample_snapshot());
        assert_eq!(PENDING_GATEWAY_LOGS.load(Ordering::Acquire), 0);
    }
}
