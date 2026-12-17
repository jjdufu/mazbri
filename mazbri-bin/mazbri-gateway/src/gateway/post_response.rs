use super::execution::{ProxyBody, UpstreamRouteMetadata};
use super::serializer::{proxy_body_encoding, proxy_body_to_json_value};
use crate::router::AppState;
use axum::http::HeaderMap;
use mazbri_billing::BillingService;
use mazbri_billing::{BillingCalculator, RateConfig, ServedBy, UsageOutboxEvent};
use mazbri_callback::repository;
use mazbri_core::TraceContext;
use mazbri_core::num::SaturatingFrom;
use mazbri_product::model::TenantProductDetail;
use mazbri_rpc::BillingCode;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{Instrument as _, error, info, warn};
use uuid::Uuid;

use super::state::{GatewayRequest, ProxyState};

pub(crate) struct CallbackPayloadContext<'a> {
    pub request_id: &'a str,
    pub tenant_id: Uuid,
    pub product_code: &'a str,
    pub status: u16,
    pub body: &'a ProxyBody,
    pub error: Option<&'a str>,
    pub response_bytes: u64,
    pub content_type: Option<&'a str>,
}

impl CallbackPayloadContext<'_> {
    pub fn build_payload(&self) -> serde_json::Value {
        let mut payload = serde_json::Map::new();
        payload.insert(
            "event_id".to_string(),
            serde_json::Value::String(self.request_id.to_string()),
        );
        payload.insert(
            "tenant_id".to_string(),
            serde_json::Value::String(self.tenant_id.to_string()),
        );
        payload.insert(
            "product_id".to_string(),
            serde_json::Value::String(self.product_code.to_string()),
        );
        payload.insert(
            "status".to_string(),
            serde_json::Value::Number(serde_json::Number::from(self.status)),
        );
        payload.insert(
            "success".to_string(),
            serde_json::Value::Bool((200..300).contains(&self.status)),
        );
        payload.insert("data".to_string(), proxy_body_to_json_value(self.body));
        if let Some(error) = self.error {
            payload.insert(
                "error".to_string(),
                serde_json::Value::String(error.to_string()),
            );
        }
        payload.insert(
            "response_bytes".to_string(),
            serde_json::Value::Number(serde_json::Number::from(self.response_bytes)),
        );
        payload.insert(
            "body_encoding".to_string(),
            serde_json::Value::String(proxy_body_encoding(self.body).to_string()),
        );
        if matches!(self.body, ProxyBody::Text(_) | ProxyBody::Binary(_)) {
            let content_type = self.content_type.unwrap_or(match self.body {
                ProxyBody::Text(_) => "text/plain; charset=utf-8",
                ProxyBody::Binary(_) => "application/octet-stream",
                _ => unreachable!(),
            });
            payload.insert(
                "content_type".to_string(),
                serde_json::Value::String(content_type.to_string()),
            );
        }
        serde_json::Value::Object(payload)
    }
}

const CALLBACK_DB_HARD_TIMEOUT: Duration = Duration::from_secs(2);

/// 全量活跃回调订阅快照：`None` 表示尚未完成首次成功加载（降级回源兜底）。
type ActiveSubscriptionMap = HashMap<(Uuid, Uuid), Uuid>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotLookup {
    Ready(Option<Uuid>),
    NotLoaded,
}

struct CallbackSubscriptionSnapshot(arc_swap::ArcSwapOption<ActiveSubscriptionMap>);

impl CallbackSubscriptionSnapshot {
    fn empty() -> Self {
        Self(arc_swap::ArcSwapOption::empty())
    }

    fn is_known_absent(&self, tenant_id: Uuid, product_id: Uuid) -> bool {
        self.0
            .load()
            .as_ref()
            .is_some_and(|map| !map.contains_key(&(tenant_id, product_id)))
    }

    fn lookup(&self, tenant_id: Uuid, product_id: Uuid) -> SnapshotLookup {
        self.0
            .load()
            .as_ref()
            .map_or(SnapshotLookup::NotLoaded, |map| {
                SnapshotLookup::Ready(map.get(&(tenant_id, product_id)).copied())
            })
    }

    async fn refresh_with<F, Fut>(&self, loader: F) -> Result<usize, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ActiveSubscriptionMap, String>>,
    {
        let map = tokio::time::timeout(CALLBACK_DB_HARD_TIMEOUT, loader())
            .await
            .map_err(|_| {
                format!(
                    "list_active_subscription_ids timed out after {}ms",
                    CALLBACK_DB_HARD_TIMEOUT.as_millis()
                )
            })??;
        let count = map.len();
        self.0.store(Some(Arc::new(map)));
        Ok(count)
    }
}

static CALLBACK_SUBSCRIPTION_SNAPSHOT: LazyLock<CallbackSubscriptionSnapshot> =
    LazyLock::new(CallbackSubscriptionSnapshot::empty);

pub(crate) async fn refresh_callback_subscription_snapshot(
    db: &sqlx::PgPool,
) -> Result<usize, String> {
    CALLBACK_SUBSCRIPTION_SNAPSHOT
        .refresh_with(|| async {
            repository::list_active_subscription_ids(db)
                .await
                .map_err(|err| err.to_string())
        })
        .await
}

pub(crate) fn is_callback_known_absent(tenant_id: Uuid, product_id: Uuid) -> bool {
    CALLBACK_SUBSCRIPTION_SNAPSHOT.is_known_absent(tenant_id, product_id)
}

pub(crate) async fn enqueue_callback_delivery(
    state: &ProxyState,
    product_id: Uuid,
    ctx: CallbackPayloadContext<'_>,
) {
    let subscription_id = match CALLBACK_SUBSCRIPTION_SNAPSHOT.lookup(ctx.tenant_id, product_id) {
        SnapshotLookup::Ready(sub_id) => sub_id,
        SnapshotLookup::NotLoaded => match tokio::time::timeout(
            CALLBACK_DB_HARD_TIMEOUT,
            repository::find_active_subscription(&state.db, ctx.tenant_id, product_id),
        )
        .await
        {
            Ok(Ok(sub)) => sub.map(|s| s.id),
            Ok(Err(error)) => {
                warn!(
                    tenant_id = %ctx.tenant_id,
                    product_id = %ctx.product_code,
                    error = %error,
                    "Failed to query callback subscription (snapshot not ready)"
                );
                return;
            }
            Err(_) => {
                warn!(
                    tenant_id = %ctx.tenant_id,
                    product_id = %ctx.product_code,
                    timeout_ms = CALLBACK_DB_HARD_TIMEOUT.as_millis(),
                    "Callback subscription fallback lookup timed out"
                );
                return;
            }
        },
    };
    let Some(subscription_id) = subscription_id else {
        return;
    };
    let payload = ctx.build_payload();
    match tokio::time::timeout(
        CALLBACK_DB_HARD_TIMEOUT,
        repository::enqueue_callback(&state.db, subscription_id, ctx.request_id, &payload),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            warn!(
                subscription_id = %subscription_id,
                request_id = %ctx.request_id,
                error = %error,
                "Failed to enqueue callback delivery"
            );
        }
        Err(_) => {
            warn!(
                subscription_id = %subscription_id,
                request_id = %ctx.request_id,
                timeout_ms = CALLBACK_DB_HARD_TIMEOUT.as_millis(),
                "Enqueue callback delivery timed out"
            );
        }
    }
}

pub(crate) struct UsageChargeContext<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) tenant_id: Uuid,
    pub(crate) product_detail: Option<&'a TenantProductDetail>,
    pub(crate) req: &'a GatewayRequest,
    pub(crate) request_size: u64,
    pub(crate) status: u16,
    pub(crate) response_bytes: u64,
    pub(crate) service_total_ms: i32,
    pub(crate) interaction_event_id: Uuid,
    pub(crate) idempotency_epoch_id: Option<Uuid>,
    pub(crate) served_by: ServedBy,
    pub(crate) upstream_route: Option<&'a UpstreamRouteMetadata>,
}

fn parse_non_negative_cost_decimal(raw: Option<&str>) -> Decimal {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Decimal::ZERO;
    };
    Decimal::from_str_exact(text)
        .ok()
        .filter(|d| !d.is_sign_negative())
        .unwrap_or(Decimal::ZERO)
}

/// Builds the usage event for a completed request. Returns `(event, billable)`:
/// - `event_id` binds to the per-acquisition `idempotency_epoch_id` (when present) or `interaction_event_id`,
///   guaranteeing tenant + epoch uniqueness while still deduplicating outbox/Redpanda transport retries.
/// - Only `200..=299` responses NOT served from `ServedBy::CbproFallback` are billable.
pub(crate) fn build_usage_event(
    ctx: &UsageChargeContext<'_>,
) -> Result<(UsageOutboxEvent, bool), String> {
    let billing_code = billing_code_for_status(ctx.status);
    let billable = billing_code.default_billable() && ctx.served_by != ServedBy::CbproFallback;
    let calculator = build_billing_calculator(ctx.product_detail)?;
    let calc_result = calculator.calculate_call();
    let saved_upstream_cost = if billable && ctx.served_by.is_cbpro_direct() {
        parse_non_negative_cost_decimal(ctx.upstream_route.map(|r| r.cost_price.as_ref()))
    } else {
        Decimal::ZERO
    };
    let event_id = ctx.idempotency_epoch_id.unwrap_or(ctx.interaction_event_id);
    let event = UsageOutboxEvent {
        event_id,
        request_id: ctx.request_id.to_string(),
        tenant_id: ctx.tenant_id,
        account_id: None,
        product_id: Some(ctx.req.product_id.to_string()),
        api_endpoint: ctx.req.path.clone(),
        http_method: ctx.req.method.clone(),
        response_status: ctx.status,
        request_size: i64::saturating_from(ctx.request_size),
        response_size: i64::saturating_from(ctx.response_bytes),
        billing_service_duration_ms: ctx.service_total_ms,
        billing_result: calc_result,
        billing_code: Some(i16::saturating_from(billing_code.0)),
        trace_parent: mazbri_core::trace_propagation::current_span_context()
            .map(|span_context| mazbri_core::trace_spans::traceparent_of(&span_context)),
        served_by: ctx.served_by,
        saved_upstream_cost,
    };
    Ok((event, billable))
}

pub(crate) async fn record_usage_charge(
    state: &AppState,
    request_id: &str,
    tenant_id: Uuid,
    product_code: &str,
    prebuilt: Option<UsageOutboxEvent>,
    produced: bool,
    reserved_amount: Decimal,
) -> u64 {
    let started_at = Instant::now();
    if !state.usage_record_enabled {
        if let Some(cache) = state.balance_cache.as_ref() {
            cache.release(tenant_id, reserved_amount);
        }
        return mazbri_core::num::micros_u64(started_at.elapsed());
    }
    let Some(billing_state) = state.billing_state.as_ref() else {
        if let Some(cache) = state.balance_cache.as_ref() {
            cache.release(tenant_id, reserved_amount);
        }
        return mazbri_core::num::micros_u64(started_at.elapsed());
    };
    let Some(usage_outbox_event) = prebuilt else {
        if let Some(cache) = state.balance_cache.as_ref() {
            cache.release(tenant_id, reserved_amount);
        }
        return mazbri_core::num::micros_u64(started_at.elapsed());
    };
    let calc_result = usage_outbox_event.billing_result.clone();
    if produced {
        // L1: already enqueued for background batch produce; reconcile reservation delta (zero double subtraction!).
        if let Some(cache) = state.balance_cache.as_ref() {
            cache.settle(tenant_id, reserved_amount, calc_result.amount);
        }
        return mazbri_core::num::micros_u64(started_at.elapsed());
    }
    let service = &billing_state.billing_service;
    match deliver_usage_event(service, usage_outbox_event, CHARGE_RETRY_ATTEMPTS).await {
        Delivery::Done => {
            if let Some(cache) = state.balance_cache.as_ref() {
                cache.settle(tenant_id, reserved_amount, calc_result.amount);
            }
        }
        Delivery::Transient(event, error) => {
            if let Some(cache) = state.balance_cache.as_ref() {
                cache.settle(tenant_id, reserved_amount, calc_result.amount);
            }
            warn!(
                request_id = %request_id,
                tenant_id = %tenant_id,
                product_id = %product_code,
                error = %error,
                "Usage charge still failing after retries; deferring to background retry queue"
            );
            defer_usage_event(service, *event);
        }
    }
    mazbri_core::num::micros_u64(started_at.elapsed())
}

/// In-request retries before handing the event to the background retry queue.
const CHARGE_RETRY_ATTEMPTS: u32 = 4;
/// Background retry queue capacity (events kept in memory while the DB is unavailable).
const DEFERRED_QUEUE_CAPACITY: usize = 200_000;
const DEFERRED_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Exponential backoff: 100, 200, 400, 800 ms … capped at 1.6 s.
pub(crate) fn charge_backoff(attempt: u32) -> Duration {
    Duration::from_millis((100u64 << attempt.min(4)).min(1_600))
}

pub(crate) enum Delivery {
    Done,
    Transient(Box<UsageOutboxEvent>, String),
}

pub(crate) async fn deliver_usage_event(
    service: &BillingService,
    mut event: UsageOutboxEvent,
    attempts: u32,
) -> Delivery {
    let mut last_error = String::new();
    for attempt in 0..attempts.max(1) {
        if attempt > 0 {
            tokio::time::sleep(charge_backoff(attempt - 1)).await;
        }
        if event.account_id.is_none() {
            match service.try_get_account_id(event.tenant_id).await {
                Ok(Some(account_id)) => event.account_id = Some(account_id),
                Ok(None) => {
                    // Keep event.account_id = None and persist to usage_outbox so newly
                    // created accounts are never silently dropped.
                }
                Err(error) => {
                    last_error = format!("account lookup: {error}");
                    warn!(attempt, tenant_id = %event.tenant_id, error = %error, "Usage charge account lookup failed; retrying");
                    continue;
                }
            }
        }
        match service.enqueue_usage_outbox(event.clone()).await {
            Ok(()) => return Delivery::Done,
            Err(error) => {
                last_error = format!("outbox enqueue: {error}");
                warn!(attempt, event_id = %event.event_id, error = %error, "Failed to enqueue usage outbox event; retrying");
            }
        }
    }
    Delivery::Transient(Box::new(event), last_error)
}

static DEFERRED_TX: OnceLock<mpsc::Sender<UsageOutboxEvent>> = OnceLock::new();
static INFLIGHT_POST_TASKS: AtomicUsize = AtomicUsize::new(0);
static DEFERRED_PENDING: LazyLock<Mutex<HashMap<Uuid, (String, Decimal)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn pending_lock() -> std::sync::MutexGuard<'static, HashMap<Uuid, (String, Decimal)>> {
    DEFERRED_PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn outstanding_charges() -> (usize, usize) {
    (
        INFLIGHT_POST_TASKS.load(Ordering::Acquire),
        pending_lock().len(),
    )
}

pub async fn drain_on_shutdown(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let (inflight, deferred) = outstanding_charges();
    info!(
        inflight,
        deferred,
        timeout_ms = mazbri_core::num::millis_u64(timeout),
        "Draining usage charges before exit"
    );
    loop {
        let (inflight, deferred) = outstanding_charges();
        if inflight == 0 && deferred == 0 {
            info!("Usage charge drain complete; nothing pending");
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (inflight, _) = outstanding_charges();
    let remaining: Vec<(Uuid, (String, Decimal))> = pending_lock()
        .iter()
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    for (event_id, (request_id, amount)) in &remaining {
        error!(
            event_id = %event_id,
            request_id = %request_id,
            amount = %amount,
            "Usage charge LOST at shutdown: deferred charge not delivered before drain timeout"
        );
    }
    error!(
        inflight,
        deferred = remaining.len(),
        "Usage charge drain timed out"
    );
}

pub(crate) fn defer_usage_event(service: &Arc<BillingService>, event: UsageOutboxEvent) {
    let sender = DEFERRED_TX.get_or_init(|| {
        let (tx, mut rx) = mpsc::channel::<UsageOutboxEvent>(DEFERRED_QUEUE_CAPACITY);
        let service = Arc::clone(service);
        tokio::spawn(async move {
            while let Some(mut event) = rx.recv().await {
                let event_key = event.event_id;
                loop {
                    match deliver_usage_event(&service, event, CHARGE_RETRY_ATTEMPTS).await {
                        Delivery::Done => {
                            pending_lock().remove(&event_key);
                            info!(event_id = %event_key, "Deferred usage charge delivered");
                            break;
                        }
                        Delivery::Transient(back, err) => {
                            warn!(error = %err, "Deferred usage charge still failing; will retry");
                            event = *back;
                            tokio::time::sleep(DEFERRED_RETRY_INTERVAL).await;
                        }
                    }
                }
            }
        });
        tx
    });
    pending_lock().insert(
        event.event_id,
        (event.request_id.clone(), event.billing_result.amount),
    );
    if let Err(error) = sender.try_send(event) {
        let event = match error {
            mpsc::error::TrySendError::Full(e) | mpsc::error::TrySendError::Closed(e) => e,
        };
        pending_lock().remove(&event.event_id);
        error!(
            event_id = %event.event_id,
            request_id = %event.request_id,
            tenant_id = %event.tenant_id,
            amount = %event.billing_result.amount,
            "Usage charge LOST: deferred retry queue full or closed"
        );
    }
}

pub(crate) struct PostResponseTaskArgs {
    pub(crate) request_id: String,
    pub(crate) trace_context: TraceContext,
    pub(crate) tenant_id: Uuid,
    pub(crate) product_code: Arc<str>,
    pub(crate) body: ProxyBody,
    pub(crate) status: u16,
    pub(crate) error: Option<String>,
    pub(crate) response_bytes: u64,
    pub(crate) content_type: Option<String>,
    pub(crate) tenant_product_id: Uuid,
    pub(crate) reserved_amount: Decimal,
    pub(crate) upstream_route: Option<UpstreamRouteMetadata>,
    pub(crate) usage_event: Option<UsageOutboxEvent>,
    pub(crate) usage_event_produced: bool,
}

/// Counts a running post-response task; decremented on drop (also on panic).
struct InflightGuard;
impl InflightGuard {
    fn new() -> Self {
        INFLIGHT_POST_TASKS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for InflightGuard {
    fn drop(&mut self) {
        INFLIGHT_POST_TASKS.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn run_post_response_work(state: &AppState, args: &mut PostResponseTaskArgs) {
    let callback_task = enqueue_callback_delivery(
        &state.proxy_state,
        args.tenant_product_id,
        CallbackPayloadContext {
            request_id: &args.request_id,
            tenant_id: args.tenant_id,
            product_code: &args.product_code,
            status: args.status,
            body: &args.body,
            error: args.error.as_deref(),
            response_bytes: args.response_bytes,
            content_type: args.content_type.as_deref(),
        },
    );
    let usage_event = args.usage_event.take();
    let billing_task = record_usage_charge(
        state,
        &args.request_id,
        args.tenant_id,
        &args.product_code,
        usage_event,
        args.usage_event_produced,
        args.reserved_amount,
    );
    let ((), _billing_record_us) = tokio::join!(callback_task, billing_task);
}

pub(crate) fn spawn_post_response_tasks(state: &AppState, mut args: PostResponseTaskArgs) {
    let state = state.clone();
    let reconcile_info = args
        .usage_event
        .as_ref()
        .filter(|_| !args.usage_event_produced)
        .map(|ev| (ev.event_id, ev.billing_result.amount));
    let guard = InflightGuard::new();
    let orig_sc = mazbri_core::trace_propagation::current_span_context();
    let orig_traceparent = orig_sc
        .as_ref()
        .map(mazbri_core::trace_spans::traceparent_of);
    let orig_sampled = if let Some(ref sc) = orig_sc {
        sc.is_sampled()
    } else {
        args.trace_context.sampled
    };

    tokio::spawn(async move {
        let _guard = guard;
        let trace_context = args.trace_context.clone();
        let tenant_id = args.tenant_id;
        let reserved_amount = args.reserved_amount;
        let request_id_snapshot = args.request_id.clone();
        let route = args.upstream_route.as_ref();
        let post_span = tracing::info_span!(
            parent: None,
            "post_response",
            linked_sampled = orig_sampled,
            product_id = %args.product_code,
            request_id = %args.request_id,
            attempt_order = i64::from(route.map_or(0, |r| r.attempt_order)),
            upstream_mode = %route.map_or("", |r| r.upstream_mode.as_ref()),
        );
        if let Some(tp) = orig_traceparent.as_deref() {
            mazbri_core::trace_spans::add_links(&post_span, std::iter::once(tp));
        }

        let scoped = mazbri_core::scope_request_trace(
            trace_context.clone(),
            run_post_response_work(&state, &mut args).instrument(post_span),
        );
        let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            mazbri_core::panic_policy::recoverable(scoped),
        ))
        .await;
        if let Err(payload) = outcome {
            let err = mazbri_core::panic_policy::PanicError::from_payload(payload.as_ref());
            error!(
                subtask = "post_response",
                request_id = %trace_context.request_id,
                trace_id = %trace_context.trace_id,
                panic = %err.message,
                "Request subtask panicked and was contained"
            );
            if let Some((event_id, amount)) = reconcile_info {
                error!(
                    event_id = %event_id,
                    request_id = %request_id_snapshot,
                    tenant_id = %tenant_id,
                    amount = %amount,
                    "Post-response subtask panicked before outbox confirmation; manual billing reconciliation required"
                );
            } else if let Some(cache) = state.balance_cache.as_ref() {
                cache.release(tenant_id, reserved_amount);
            }
        }
    });
}

pub(crate) fn build_billing_calculator(
    product_detail: Option<&TenantProductDetail>,
) -> Result<BillingCalculator, String> {
    let Some(detail) = product_detail else {
        error!("Missing tenant product detail when building billing calculator");
        return Err("missing tenant product detail for unit_price calculation".to_string());
    };
    let raw_price = detail.unit_price.trim();
    if raw_price.is_empty()
        || raw_price != detail.unit_price
        || raw_price.starts_with('-')
        || raw_price.starts_with('+')
    {
        error!(
            product_code = %detail.product_code,
            unit_price = %detail.unit_price,
            "Invalid tenant product unit_price format; refusing default fallback"
        );
        return Err(format!(
            "invalid unit_price '{}' for product {}",
            detail.unit_price, detail.product_code
        ));
    }
    let unit_price = Decimal::from_str_exact(raw_price).map_err(|err| {
        error!(
            product_code = %detail.product_code,
            unit_price = %detail.unit_price,
            error = %err,
            "Failed to parse tenant product unit_price; refusing default fallback"
        );
        format!(
            "invalid unit_price '{}' for product {}: {err}",
            detail.unit_price, detail.product_code
        )
    })?;
    if unit_price.is_sign_negative() {
        error!(
            product_code = %detail.product_code,
            unit_price = %detail.unit_price,
            "Negative tenant product unit_price rejected"
        );
        return Err(format!(
            "negative unit_price '{}' for product {}",
            detail.unit_price, detail.product_code
        ));
    }
    Ok(BillingCalculator::new(RateConfig {
        per_call_rate: unit_price,
        tier_name: detail.product_code.clone(),
    }))
}

#[must_use]
pub(crate) const fn billing_code_for_status(status: u16) -> BillingCode {
    match status {
        200..=299 => BillingCode::SUCCESS,
        404 => BillingCode::NOT_FOUND,
        408 => BillingCode::UPSTREAM_TIMEOUT,
        429 => BillingCode::RATE_LIMIT_EXCEEDED,
        500..=599 => BillingCode::UPSTREAM_ERROR,
        // Uncategorized 4xx and unexpected status codes map to non-billable BAD_REQUEST.
        _ => BillingCode::BAD_REQUEST,
    }
}

pub(crate) fn content_length(headers: &HeaderMap) -> usize {
    headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod charge_retry_tests {
    use super::{
        BillingCode, GatewayRequest, UsageChargeContext, Uuid, billing_code_for_status,
        build_usage_event, charge_backoff,
    };
    use std::time::Duration;

    #[test]
    fn inflight_guard_counts() {
        let before = super::outstanding_charges().0;
        let g = super::InflightGuard::new();
        assert_eq!(super::outstanding_charges().0, before + 1);
        drop(g);
        assert_eq!(super::outstanding_charges().0, before);
    }

    #[tokio::test]
    async fn drain_returns_immediately_when_idle() {
        let started = std::time::Instant::now();
        super::drain_on_shutdown(Duration::from_secs(5)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(charge_backoff(0), Duration::from_millis(100));
        assert_eq!(charge_backoff(1), Duration::from_millis(200));
        assert_eq!(charge_backoff(3), Duration::from_millis(800));
        assert_eq!(charge_backoff(4), Duration::from_millis(1_600));
        assert_eq!(charge_backoff(30), Duration::from_millis(1_600));
    }

    #[test]
    fn four_xx_statuses_map_to_non_billable_bad_request() {
        for status in [400, 401, 402, 403, 409, 413, 422] {
            let code = billing_code_for_status(status);
            assert_eq!(code, BillingCode::BAD_REQUEST, "status={status}");
            assert!(
                !code.default_billable(),
                "status={status} must not be billable"
            );
        }
        assert!(billing_code_for_status(200).default_billable());
        assert!(!billing_code_for_status(502).default_billable());
    }

    #[test]
    fn usage_event_binds_epoch_id_and_skips_cbpro_fallback_billing() {
        let req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"8000000001","path":"/v1","method":"POST"}"#)
                .unwrap();
        let interaction_id = Uuid::now_v7();
        let epoch_id = Uuid::now_v7();
        let now = chrono::Utc::now();
        let product_detail = mazbri_product::model::TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: "8000000001".to_string(),
            product_name: "Test Product".to_string(),
            description: None,
            timeout_secs: 30,
            enabled: true,
            cb_pro_enabled: false,
            cb_failure_threshold: 5,
            cb_success_threshold: 2,
            cb_cooldown_secs: 60,
            unit_price: "0.05".to_string(),
            currency: "CNY".to_string(),
            cb_pro_fallback: false,
            config: mazbri_product::model::TenantProductConfig::default(),
            created_at: now,
            updated_at: now,
        };

        let route = super::UpstreamRouteMetadata {
            supplier_id: Uuid::new_v4().to_string().into(),
            supplier_code: "SUP1".into(),
            channel_id: Uuid::new_v4().to_string().into(),
            channel_code: "CH1".into(),
            upstream_url: "https://upstream.example.com".into(),
            route_template: "/v1".into(),
            attempt_order: 0,
            upstream_mode: "http_json".into(),
            contract_id: "".into(),
            cost_price: "0.025000".into(),
        };

        let (live_event, live_billable) = build_usage_event(&UsageChargeContext {
            request_id: &Uuid::now_v7().to_string(),
            tenant_id: Uuid::new_v4(),
            product_detail: Some(&product_detail),
            req: &req,
            request_size: 128,
            status: 200,
            response_bytes: 256,
            service_total_ms: 15,
            interaction_event_id: interaction_id,
            idempotency_epoch_id: Some(epoch_id),
            served_by: super::ServedBy::Upstream,
            upstream_route: Some(&route),
        })
        .expect("valid unit price");
        assert!(live_billable);
        assert_eq!(live_event.event_id, epoch_id);
        assert_eq!(live_event.served_by, super::ServedBy::Upstream);
        assert_eq!(live_event.saved_upstream_cost, super::Decimal::ZERO);

        let mut bad_detail = product_detail;
        bad_detail.unit_price = "not-a-decimal".to_string();
        assert!(
            super::build_billing_calculator(Some(&bad_detail)).is_err(),
            "corrupt unit_price must fail explicitly instead of defaulting to 0.001"
        );
    }

    #[test]
    fn usage_event_attributes_all_served_by_modes_correctly() {
        let req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"8000000001","path":"/v1","method":"POST"}"#)
                .unwrap();
        let now = chrono::Utc::now();
        let product_detail = mazbri_product::model::TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: "8000000001".to_string(),
            product_name: "Test Product".to_string(),
            description: None,
            timeout_secs: 30,
            enabled: true,
            cb_pro_enabled: true,
            cb_failure_threshold: 5,
            cb_success_threshold: 2,
            cb_cooldown_secs: 60,
            unit_price: "0.05".to_string(),
            currency: "CNY".to_string(),
            cb_pro_fallback: false,
            config: mazbri_product::model::TenantProductConfig::default(),
            created_at: now,
            updated_at: now,
        };
        let route = super::UpstreamRouteMetadata {
            supplier_id: Uuid::new_v4().to_string().into(),
            supplier_code: "SUP1".into(),
            channel_id: Uuid::new_v4().to_string().into(),
            channel_code: "CH1".into(),
            upstream_url: "https://upstream.example.com".into(),
            route_template: "/v1".into(),
            attempt_order: 0,
            upstream_mode: "http_json".into(),
            contract_id: "".into(),
            cost_price: "0.025000".into(),
        };
        let cases = [
            (super::ServedBy::Upstream, true, "0"),
            (super::ServedBy::ResponseCache, true, "0"),
            (super::ServedBy::CbproInline, true, "0.025000"),
            (super::ServedBy::CbproVault, true, "0.025000"),
            (super::ServedBy::CbproFallback, false, "0"),
        ];
        for (served_by, expect_billable, expect_saved) in cases {
            let (ev, billable) = build_usage_event(&UsageChargeContext {
                request_id: &Uuid::now_v7().to_string(),
                tenant_id: Uuid::new_v4(),
                product_detail: Some(&product_detail),
                req: &req,
                request_size: 128,
                status: 200,
                response_bytes: 256,
                service_total_ms: 15,
                interaction_event_id: Uuid::now_v7(),
                idempotency_epoch_id: None,
                served_by,
                upstream_route: Some(&route),
            })
            .expect("valid unit price");
            assert_eq!(billable, expect_billable, "served_by={served_by:?}");
            assert_eq!(ev.served_by, served_by);
            assert_eq!(
                ev.saved_upstream_cost,
                super::Decimal::from_str_exact(expect_saved).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn callback_subscription_snapshot_lifecycle_and_error_retention() {
        use super::{ActiveSubscriptionMap, CallbackSubscriptionSnapshot, SnapshotLookup};

        let snapshot = CallbackSubscriptionSnapshot::empty();
        let tenant = Uuid::now_v7();
        let product = Uuid::now_v7();
        let sub_id = Uuid::now_v7();

        // 1. Before initial load: unknown (not known absent), lookup returns NotLoaded -> DB fallback.
        assert!(!snapshot.is_known_absent(tenant, product));
        assert_eq!(snapshot.lookup(tenant, product), SnapshotLookup::NotLoaded);

        // 2. Loaded empty table: known absent -> hot path skips DB and task spawn.
        let count = snapshot
            .refresh_with(|| async { Ok(ActiveSubscriptionMap::new()) })
            .await
            .expect("empty refresh ok");
        assert_eq!(count, 0);
        assert!(snapshot.is_known_absent(tenant, product));
        assert_eq!(
            snapshot.lookup(tenant, product),
            SnapshotLookup::Ready(None)
        );

        // 3. Added subscription becomes immediately visible on refresh.
        let count = snapshot
            .refresh_with(|| async move {
                let mut m = ActiveSubscriptionMap::new();
                m.insert((tenant, product), sub_id);
                Ok(m)
            })
            .await
            .expect("populated refresh ok");
        assert_eq!(count, 1);
        assert!(!snapshot.is_known_absent(tenant, product));
        assert_eq!(
            snapshot.lookup(tenant, product),
            SnapshotLookup::Ready(Some(sub_id))
        );

        // 4. Refresh error retains previous valid snapshot and propagates Err for backoff retry.
        let err = snapshot
            .refresh_with(|| async { Err("db connection lost".to_string()) })
            .await
            .expect_err("must propagate error");
        assert!(err.contains("db connection lost"));
        assert!(!snapshot.is_known_absent(tenant, product));
        assert_eq!(
            snapshot.lookup(tenant, product),
            SnapshotLookup::Ready(Some(sub_id))
        );

        // 5. Deleting subscription and refreshing immediately removes entry.
        let count = snapshot
            .refresh_with(|| async { Ok(ActiveSubscriptionMap::new()) })
            .await
            .expect("delete refresh ok");
        assert_eq!(count, 0);
        assert!(snapshot.is_known_absent(tenant, product));
        assert_eq!(
            snapshot.lookup(tenant, product),
            SnapshotLookup::Ready(None)
        );
    }
}
