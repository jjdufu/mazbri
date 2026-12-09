use super::execution::{ProxyBody, UpstreamRouteMetadata};
use super::serializer::{proxy_body_encoding, proxy_body_to_json_value};
use crate::router::AppState;
use axum::http::HeaderMap;
use mazbri_billing::BillingService;
use mazbri_billing::{BillingCalculator, RateConfig, UsageOutboxEvent};
use mazbri_callback::repository;
use mazbri_core::TraceContext;
use mazbri_core::num::SaturatingFrom;
use mazbri_product::service::TenantProductDetail;
use mazbri_rpc::BillingCode;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

/// Monotonic invalidation generation for callback subscription cache.
static CALLBACK_CACHE_GEN: AtomicU64 = AtomicU64::new(1);
static CALLBACK_NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);

const CALLBACK_CACHE_BASE_TTL: Duration = Duration::from_secs(30);
const CALLBACK_DB_HARD_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct CachedCallbackSubscription {
    subscription_id: Option<Uuid>,
    refreshed_at: Instant,
    ttl: Duration,
    generation: u64,
}

struct CallbackInflightSlot {
    slot_id: u64,
    captured_gen: u64,
    rx: tokio::sync::watch::Receiver<Option<Result<Option<Uuid>, String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackCacheLookup {
    Fresh(Option<Uuid>),
    StaleTtl(Option<Uuid>),
    MustFetch,
}

fn classify_cached_subscription(
    entry: Option<CachedCallbackSubscription>,
    cache_gen: u64,
    now: Instant,
) -> CallbackCacheLookup {
    let Some(entry) = entry else {
        return CallbackCacheLookup::MustFetch;
    };
    if entry.generation < cache_gen {
        return CallbackCacheLookup::MustFetch;
    }
    if now.saturating_duration_since(entry.refreshed_at) >= entry.ttl {
        CallbackCacheLookup::StaleTtl(entry.subscription_id)
    } else {
        CallbackCacheLookup::Fresh(entry.subscription_id)
    }
}

/// Synchronous SWR cache keyed solely by `(tenant_id, product_id)` with internal generation.
static CALLBACK_SUBSCRIPTION_CACHE: LazyLock<
    moka::sync::Cache<(Uuid, Uuid), CachedCallbackSubscription>,
> = LazyLock::new(|| moka::sync::Cache::builder().max_capacity(100_000).build());

static CALLBACK_SUBSCRIPTION_INFLIGHT: LazyLock<
    Mutex<HashMap<(Uuid, Uuid), CallbackInflightSlot>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

static CALLBACK_TTL_HASHER: LazyLock<std::collections::hash_map::RandomState> =
    LazyLock::new(std::collections::hash_map::RandomState::new);

fn jittered_callback_ttl(key: &(Uuid, Uuid)) -> Duration {
    use std::hash::BuildHasher as _;
    let base_ms = u64::try_from(CALLBACK_CACHE_BASE_TTL.as_millis()).unwrap_or(30_000);
    let span_ms = (base_ms * 3) / 10; // ±15%
    let offset_ms = CALLBACK_TTL_HASHER.hash_one(key) % (span_ms + 1);
    let min_ms = base_ms.saturating_sub(span_ms / 2);
    Duration::from_millis(min_ms.saturating_add(offset_ms).max(1_000))
}

struct CallbackCleanupGuard {
    key: (Uuid, Uuid),
    slot_id: u64,
    tx: tokio::sync::watch::Sender<Option<Result<Option<Uuid>, String>>>,
    sent: bool,
}

impl Drop for CallbackCleanupGuard {
    fn drop(&mut self) {
        {
            let mut map = CALLBACK_SUBSCRIPTION_INFLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if map
                .get(&self.key)
                .is_some_and(|slot| slot.slot_id == self.slot_id)
            {
                map.remove(&self.key);
            }
        }
        if !self.sent {
            let _ = self.tx.send(Some(Err("cancelled".to_string())));
        }
    }
}

pub(crate) fn is_callback_known_absent(tenant_id: Uuid, product_id: Uuid) -> bool {
    let cache_gen = CALLBACK_CACHE_GEN.load(Ordering::Acquire);
    CALLBACK_SUBSCRIPTION_CACHE
        .get(&(tenant_id, product_id))
        .is_some_and(|entry| {
            entry.subscription_id.is_none()
                && entry.generation >= cache_gen
                && entry.refreshed_at.elapsed() < entry.ttl
        })
}

pub(crate) fn clear_callback_subscription_cache() {
    CALLBACK_CACHE_GEN.fetch_add(1, Ordering::AcqRel);
}

fn spawn_callback_subscription_refresh(
    db: Arc<sqlx::PgPool>,
    tenant_id: Uuid,
    product_id: Uuid,
) -> tokio::sync::watch::Receiver<Option<Result<Option<Uuid>, String>>> {
    let key = (tenant_id, product_id);
    let (slot_id, captured_gen, tx, rx) = {
        let mut map = CALLBACK_SUBSCRIPTION_INFLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_gen = CALLBACK_CACHE_GEN.load(Ordering::Acquire);
        if let Some(existing) = map.get(&key)
            && existing.captured_gen >= current_gen
        {
            return existing.rx.clone();
        }
        let slot_id = CALLBACK_NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::watch::channel(None);
        map.insert(
            key,
            CallbackInflightSlot {
                slot_id,
                captured_gen: current_gen,
                rx: rx.clone(),
            },
        );
        (slot_id, current_gen, tx, rx)
    };

    let mut guard = CallbackCleanupGuard {
        key,
        slot_id,
        tx,
        sent: false,
    };
    tokio::spawn(async move {
        let result = match tokio::time::timeout(
            CALLBACK_DB_HARD_TIMEOUT,
            repository::find_active_subscription(&db, tenant_id, product_id),
        )
        .await
        {
            Ok(Ok(sub)) => Ok(sub.map(|s| s.id)),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!(
                "find_active_subscription timed out after {}ms",
                CALLBACK_DB_HARD_TIMEOUT.as_millis()
            )),
        };
        {
            let mut map = CALLBACK_SUBSCRIPTION_INFLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if map.get(&key).is_some_and(|slot| slot.slot_id == slot_id) {
                map.remove(&key);
                if let Ok(sub_id) = result
                    && captured_gen >= CALLBACK_CACHE_GEN.load(Ordering::Acquire)
                {
                    let ttl = jittered_callback_ttl(&key);
                    CALLBACK_SUBSCRIPTION_CACHE.insert(
                        key,
                        CachedCallbackSubscription {
                            subscription_id: sub_id,
                            refreshed_at: Instant::now(),
                            ttl,
                            generation: captured_gen,
                        },
                    );
                }
            }
        }
        guard.sent = true;
        let _ = guard.tx.send(Some(result));
    });

    rx
}

pub(crate) async fn enqueue_callback_delivery(
    state: &ProxyState,
    product_id: Uuid,
    ctx: CallbackPayloadContext<'_>,
) {
    let cache_gen = CALLBACK_CACHE_GEN.load(Ordering::Acquire);
    let cache_key = (ctx.tenant_id, product_id);
    let subscription_id = match classify_cached_subscription(
        CALLBACK_SUBSCRIPTION_CACHE.get(&cache_key),
        cache_gen,
        Instant::now(),
    ) {
        CallbackCacheLookup::Fresh(id) => id,
        CallbackCacheLookup::StaleTtl(id) => {
            let _ = spawn_callback_subscription_refresh(
                Arc::clone(&state.db),
                ctx.tenant_id,
                product_id,
            );
            id
        }
        CallbackCacheLookup::MustFetch => {
            let mut rx = spawn_callback_subscription_refresh(
                Arc::clone(&state.db),
                ctx.tenant_id,
                product_id,
            );
            if let Ok(Ok(val)) =
                tokio::time::timeout(CALLBACK_DB_HARD_TIMEOUT, rx.wait_for(Option::is_some)).await
            {
                match val.as_ref() {
                    Some(Ok(id)) => *id,
                    Some(Err(error)) => {
                        warn!(
                            tenant_id = %ctx.tenant_id,
                            product_id = %ctx.product_code,
                            error = %error,
                            "Failed to query callback subscription"
                        );
                        return;
                    }
                    None => return,
                }
            } else {
                warn!(
                    tenant_id = %ctx.tenant_id,
                    product_id = %ctx.product_code,
                    "Callback subscription lookup timed out"
                );
                return;
            }
        }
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
    pub(crate) from_cbpro_fallback: bool,
}

/// Builds the usage event for a completed request. Returns `(event, billable)`:
/// - `event_id` binds to the per-acquisition `idempotency_epoch_id` (when present) or `interaction_event_id`,
///   guaranteeing tenant + epoch uniqueness while still deduplicating outbox/Redpanda transport retries.
/// - Only `200..=299` responses NOT served from `from_cbpro_fallback` are billable.
pub(crate) fn build_usage_event(
    ctx: &UsageChargeContext<'_>,
) -> Result<(UsageOutboxEvent, bool), String> {
    let billing_code = billing_code_for_status(ctx.status);
    let billable = billing_code.default_billable() && !ctx.from_cbpro_fallback;
    let calculator = build_billing_calculator(ctx.product_detail)?;
    let calc_result = calculator.calculate_call();
    let event_id = ctx.idempotency_epoch_id.unwrap_or(ctx.interaction_event_id);
    let event = UsageOutboxEvent {
        event_id,
        request_id: ctx.request_id.to_string(),
        tenant_id: ctx.tenant_id,
        account_id: None,
        product_id: Some(ctx.req.product_id.clone()),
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
    pub(crate) product_code: String,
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
            upstream_mode = %route.map_or("", |r| r.upstream_mode.as_str()),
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
        let product_detail = mazbri_product::service::TenantProductDetail {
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
            from_cbpro_fallback: false,
        })
        .expect("valid unit price");
        assert!(live_billable);
        assert_eq!(live_event.event_id, epoch_id);

        let (_, fallback_billable) = build_usage_event(&UsageChargeContext {
            request_id: &Uuid::now_v7().to_string(),
            tenant_id: Uuid::new_v4(),
            product_detail: Some(&product_detail),
            req: &req,
            request_size: 128,
            status: 200,
            response_bytes: 256,
            service_total_ms: 15,
            interaction_event_id: interaction_id,
            idempotency_epoch_id: None,
            from_cbpro_fallback: true,
        })
        .expect("valid unit price");
        assert!(
            !fallback_billable,
            "CBPro fallback responses must never be billed as live upstream calls"
        );

        let mut bad_detail = product_detail;
        bad_detail.unit_price = "not-a-decimal".to_string();
        assert!(
            super::build_billing_calculator(Some(&bad_detail)).is_err(),
            "corrupt unit_price must fail explicitly instead of defaulting to 0.001"
        );
    }

    #[test]
    fn callback_cache_invalidation_generation_forces_sync_fetch_while_ttl_uses_swr() {
        use super::{
            CachedCallbackSubscription, CallbackCacheLookup, classify_cached_subscription,
        };
        use std::time::Instant;

        let now = Instant::now();
        let sub_id = Uuid::now_v7();
        let entry = CachedCallbackSubscription {
            subscription_id: Some(sub_id),
            refreshed_at: now,
            ttl: Duration::from_secs(30),
            generation: 5,
        };
        assert_eq!(
            classify_cached_subscription(None, 5, now),
            CallbackCacheLookup::MustFetch
        );
        assert_eq!(
            classify_cached_subscription(Some(entry), 5, now + Duration::from_secs(10)),
            CallbackCacheLookup::Fresh(Some(sub_id))
        );
        assert_eq!(
            classify_cached_subscription(Some(entry), 5, now + Duration::from_secs(31)),
            CallbackCacheLookup::StaleTtl(Some(sub_id))
        );
        // Explicit generation bump (create/update/delete) must never serve stale/deleted subscription.
        assert_eq!(
            classify_cached_subscription(Some(entry), 6, now + Duration::from_secs(1)),
            CallbackCacheLookup::MustFetch
        );
    }
}
